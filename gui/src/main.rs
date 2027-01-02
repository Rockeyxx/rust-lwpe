mod filter;
mod keys;
mod model;
mod presets;
mod profiles;
/// The daemon's own code for splits, so that the app edits and numbers them the same way.
#[allow(dead_code)]
#[path = "../../src/split.rs"]
mod split;

use eframe::egui;
use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use keys::{Action, BackStep, Shortcut};
use model::{Item, Kind, Prop, Settings, Status};
use serde_json::{Map, Value};
use split::{Direction, Edit, Split, Target};
use std::collections::{HashMap, HashSet};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

const FILTERS: [&str; 4] = ["All", "Scene", "Video", "Web"];
const WE_EXAMPLE: &str = "~/.local/share/Steam/steamapps/common/wallpaper_engine";

/// Tab order of the app's areas.
const SEARCH: usize = 0;
const FILTER: usize = 1;
const START: usize = 2;
const GRID: usize = 3;
const OPTIONS: usize = 4;
const PLAYLISTS: usize = 5;
const SETTINGS: usize = 6;
const REFRESH: usize = 7;

fn play_args(id: &str, screen: Option<&str>) -> Vec<String> {
    let mut a = vec!["play".to_string(), id.to_string()];
    if let Some(n) = screen {
        a.extend(["--output".to_string(), n.to_string()]);
    }
    a
}

fn playlist_args(name: &str, screen: Option<&str>) -> Vec<String> {
    let mut a = vec!["playlist".to_string(), name.to_string()];
    if let Some(n) = screen {
        a.extend(["--output".to_string(), n.to_string()]);
    }
    a
}

fn profile_args(name: &str) -> Vec<String> {
    vec!["profile".to_string(), name.to_string()]
}

fn can_play_in_window(kind: &str) -> bool {
    matches!(kind, "scene" | "video" | "web")
}

fn play_in_window_args(id: &str) -> Vec<String> {
    vec!["run".to_string(), id.to_string(), "--window".to_string()]
}

fn play_in_window_command(cli: &Path, id: &str) -> Command {
    let mut cmd = Command::new(cli);
    cmd.args(play_in_window_args(id))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    cmd
}

fn mute_args(screen: &str, muted: bool) -> Vec<String> {
    vec!["mute".into(), if muted { "on" } else { "off" }.into(), "--output".into(), screen.into()]
}

fn copy_args(from: &str, to: &str) -> Vec<String> {
    vec!["copy".into(), from.into(), to.into()]
}

fn swap_args(a: &str, b: &str) -> Vec<String> {
    vec!["swap".into(), a.into(), b.into()]
}

fn flip_args(screen: &str, flip: bool) -> Vec<String> {
    vec!["flip".into(), if flip { "on" } else { "off" }.into(), "--output".into(), screen.into()]
}

fn split_args(target: &str, edit: &Edit) -> Vec<String> {
    let edit = edit.to_string();
    std::iter::once("split").chain(edit.split(' ')).chain(["--output", target]).map(String::from).collect()
}

/// A target on monitor `name` as the CLI takes it.
fn split_target(name: &str, target: &Target) -> String {
    match target {
        Target::Monitor => name.into(),
        Target::Region(i) => format!("{name}#{}", i + 1),
        Target::Path(sides) => sides.iter().fold(name.into(), |path, &i| format!("{path}/{}", ["L", "R"][i])),
    }
}

/// A small drawing of a monitor with its regions' numbers.
fn split_preview(ui: &mut egui::Ui, split: &Split, monitor: [f64; 2]) {
    let size = egui::vec2(160.0, (160.0 * monitor[1] / monitor[0]).clamp(40.0, 240.0) as f32);
    let (area, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let visuals = ui.visuals().noninteractive();
    for i in 0..split.regions() {
        let [x, y, w, h] = split.rect(i, [size.x as u32, size.y as u32]).map(|v| v as f32);
        let rect = egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h));
        ui.painter().rect(rect, 0.0, visuals.weak_bg_fill, egui::Stroke::new(1.0_f32, visuals.fg_stroke.color), egui::StrokeKind::Middle);
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, format!("#{}", i + 1), egui::FontId::proportional(11.0), visuals.fg_stroke.color);
    }
}

fn resolve_cli_path(exe: Option<&Path>) -> PathBuf {
    exe.and_then(|e| e.parent().map(|d| d.join("rust-lwpe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("rust-lwpe"))
}

fn cli_path() -> PathBuf {
    resolve_cli_path(std::env::current_exe().ok().as_deref())
}

fn log_path() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state"))
        .join("rust-lwpe/daemon.log")
}

fn spawn_thumbs(items: Vec<(String, PathBuf)>, ctx: egui::Context) -> Receiver<(String, egui::ColorImage)> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for (id, dir) in items {
            let project = model::read_json(&dir.join("project.json"));
            let file = project.get("preview").and_then(Value::as_str).unwrap_or("preview.jpg");
            let Ok(img) = image::open(dir.join(file)) else { continue };
            let t = img.thumbnail(360, 360).to_rgba8();
            let ci = egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], t.as_raw());
            if tx.send((id, ci)).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
    rx
}

fn spawn_resolutions(items: Vec<(String, PathBuf, String)>, ctx: egui::Context) -> Receiver<(String, Option<filter::ResolutionInfo>)> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for (id, dir, kind) in items {
            let res = filter::load_resolution(&dir, &kind);
            if tx.send((id, res)).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
    rx
}

const MAX_PACTL_BYTES: u64 = 64 * 1024;
const PACTL_TIMEOUT: Duration = Duration::from_secs(2);

fn run_pactl_list(kind: &str) -> Option<String> {
    use std::io::Read;
    let mut child = Command::new("pactl")
        .args(["list", "short", kind])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = stdout.take(MAX_PACTL_BYTES + 1).read_to_end(&mut buf).is_ok();
        let _ = tx.send((ok, buf));
    });
    match rx.recv_timeout(PACTL_TIMEOUT) {
        Ok((read_ok, buf)) if buf.len() as u64 <= MAX_PACTL_BYTES => {
            if read_ok && child.wait().is_ok_and(|st| st.success()) {
                Some(String::from_utf8_lossy(&buf).into_owned())
            } else {
                None
            }
        }
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

fn spawn_sinks(ctx: egui::Context) -> Receiver<Vec<String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let sinks = run_pactl_list("sinks").map(|s| model::parse_pactl_sinks(&s)).unwrap_or_default();
        let _ = tx.send(sinks);
        ctx.request_repaint();
    });
    rx
}

fn spawn_audio_sources(ctx: egui::Context) -> Receiver<Vec<String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let sources = run_pactl_list("sources").map(|s| model::parse_pactl_sources(&s)).unwrap_or_default();
        let _ = tx.send(sources);
        ctx.request_repaint();
    });
    rx
}

/// `file_type` None picks a folder.
fn spawn_pick(ctx: egui::Context, title: String, file_type: Option<String>) -> Receiver<Option<PathBuf>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut d = rfd::FileDialog::new().set_title(title);
        if let Some(t) = &file_type {
            let (name, exts) = model::file_filter(t);
            d = d.add_filter(name, &exts).add_filter("All files", &["*"]);
        }
        let folder = file_type.is_none();
        let _ = tx.send(if folder { d.pick_folder() } else { d.pick_file() });
        ctx.request_repaint();
    });
    rx
}

fn prop_editor(ui: &mut egui::Ui, p: &Prop, v: &mut Value) -> egui::Response {
    match &p.kind {
        Kind::Bool => {
            let mut b = v.as_bool().unwrap_or(false);
            let r = ui.checkbox(&mut b, "");
            if r.changed() {
                *v = b.into();
            }
            r
        }
        Kind::Slider { min, max, step } => {
            let mut x = v.as_f64().unwrap_or(*min);
            let mut s = egui::Slider::new(&mut x, *min..=*max);
            if *step > 0.0 {
                s = s.step_by(*step);
            }
            let r = ui.add(s);
            if r.changed() {
                *v = if p.default.is_i64() && x.fract() == 0.0 { Value::from(x as i64) } else { Value::from(model::round_slider(x)) };
            }
            r
        }
        Kind::Color => {
            let mut c = model::parse_color(v);
            let r = ui.color_edit_button_rgb(&mut c);
            if r.changed() {
                *v = model::format_color(c);
            }
            r
        }
        Kind::Combo(opts) => {
            let current = opts.iter().find(|(_, val)| val == v).map(|(l, _)| l.as_str()).unwrap_or("-");
            egui::ComboBox::from_id_salt(&p.key)
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for (label, val) in opts {
                        if ui.selectable_label(val == v, label).clicked() {
                            *v = val.clone();
                        }
                    }
                })
                .response
        }
        Kind::Text => {
            let mut s = v.as_str().unwrap_or("").to_string();
            let r = ui.text_edit_singleline(&mut s);
            if r.changed() {
                *v = s.into();
            }
            r
        }
        Kind::File(_) | Kind::Dir => {
            let path = v.as_str().unwrap_or("").to_string();
            let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("None");
            ui.horizontal(|ui| {
                let r = ui.button("Browse…");
                ui.label(name);
                if !path.is_empty() && ui.small_button("Clear").clicked() {
                    *v = "".into();
                }
                r
            })
            .inner
        }
        Kind::Label => ui.label(""),
    }
}

/// Compact `(!)` indicator that shows `text` on hover or keyboard focus, and exposes it to screen readers.
fn info_tip(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let resp = ui.add(egui::Label::new(egui::RichText::new("(!)")).selectable(false).sense(egui::Sense::focusable_noninteractive()));
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), text));
    if resp.has_focus() && !resp.hovered() {
        resp.show_tooltip_text(text);
    }
    resp.on_hover_cursor(egui::CursorIcon::Help).on_hover_text(text)
}

fn wallpaper_label(item: &Item) -> String {
    format!("{} ({})", item.title, item.id)
}

/// What a load rule's target list shows as chosen: a target that is gone keeps its saved name.
fn rule_target_label(rule: &model::ApplicationRule, items: &[Item]) -> String {
    if rule.file.is_empty() {
        return "Choose…".into();
    }
    let item = items.iter().find(|i| rule.action == "loadwallpaper" && i.id == rule.file);
    item.map_or_else(|| rule.file.clone(), wallpaper_label)
}

/// The targets a load rule can have, as `(file, label)`. A saved one that is gone comes first.
fn rule_targets(rule: &model::ApplicationRule, items: &[Item], playlists: &[String], profiles: &[profiles::LocalProfile]) -> Vec<(String, String)> {
    let named = |n: &String| (n.clone(), n.clone());
    let mut out: Vec<(String, String)> = match rule.action.as_str() {
        "loadwallpaper" => items.iter().filter(|i| i.supported).map(|i| (i.id.clone(), wallpaper_label(i))).collect(),
        "loadplaylist" => playlists.iter().map(named).collect(),
        _ => profiles.iter().map(|p| named(&p.name)).collect(),
    };
    if !rule.file.is_empty() && !out.iter().any(|t| t.0 == rule.file) {
        out.insert(0, (rule.file.clone(), rule_target_label(rule, items)));
    }
    out
}

/// The keys of one global hotkey: a field to type them in, a button that waits for them, and Clear.
/// Returns whether the button was pressed.
fn hotkey_keys(ui: &mut egui::Ui, salt: &str, label: egui::Id, trigger: &mut String, waiting: bool, problem: Option<&str>) -> bool {
    ui.horizontal(|ui| {
        // A grid cell offers a text field only the 40 px it starts with, whatever its desired width.
        ui.add_sized(
            [140.0, ui.spacing().interact_size.y],
            egui::TextEdit::singleline(trigger).id_salt(("hotkey_keys", salt)).hint_text("no keys").char_limit(model::MAX_HOTKEY_TRIGGER_LEN),
        )
        .labelled_by(label);
        let pressed = ui.selectable_label(waiting, if waiting { "Press keys…" } else { "Set" }).clicked();
        if ui.add_enabled(!trigger.is_empty(), egui::Button::new("Clear").small()).clicked() {
            trigger.clear();
        }
        if let Some(problem) = problem {
            ui.label(egui::RichText::new(problem).small().color(ui.visuals().warn_fg_color));
        }
        pressed
    })
    .inner
}

/// Adds a system font for the chars in `text` that egui's bundled fonts cannot draw, so they don't show as boxes.
fn load_fallback_fonts(ctx: &egui::Context, text: &str, checked: &mut HashSet<char>, files: &mut Vec<(String, u32)>) {
    for chars in model::font_groups(&undrawable(text, checked)) {
        // A font that has one sample char can miss the rest (a Korean font with a few Hanja), so ask for one with all of them first.
        // shortcut: if no font has them all, falls back to the first char's font, upgrade to per-char coverage if labels or titles still show boxes.
        let all = chars.iter().map(|c| format!("{:x}", *c as u32)).collect::<Vec<_>>().join(" ");
        let mut found = None;
        for set in [all, format!("{:x}", chars[0] as u32)] {
            let Ok(out) = Command::new("fc-list").args(["-f", "%{file}|%{index}\n", &format!(":charset={set}")]).output() else { return };
            found = model::pick_font(&String::from_utf8_lossy(&out.stdout));
            if found.is_some() {
                break;
            }
        }
        let Some((file, index)) = found.filter(|f| !files.contains(f)) else { continue };
        let Ok(bytes) = std::fs::read(&file) else { continue };
        // egui keeps a second copy of owned font bytes but borrows static ones; each font is read once and kept until exit.
        let mut data = egui::FontData::from_static(Box::leak(bytes.into_boxed_slice()));
        data.index = index;
        let families = [egui::FontFamily::Proportional, egui::FontFamily::Monospace].map(|family| InsertFontFamily { family, priority: FontPriority::Lowest });
        ctx.add_font(FontInsert::new(&format!("{file}#{index}"), data, families.into()));
        files.push((file, index));
    }
}

/// The chars in `text` that egui's bundled fonts cannot draw; `checked` remembers every char looked at, so each is checked once.
fn undrawable(text: &str, checked: &mut HashSet<char>) -> Vec<char> {
    let todo: Vec<char> = text.chars().filter(|c| !c.is_ascii() && !c.is_control() && checked.insert(*c)).collect();
    if todo.is_empty() {
        return todo;
    }
    let bundled = egui::epaint::text::Fonts::new(1.0, 1024, egui::FontDefinitions::default());
    todo.into_iter().filter(|c| !bundled.has_glyph(&egui::FontId::default(), *c)).collect()
}

fn run_cli(cli: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cli).args(args).output().map_err(|e| format!("cannot run {}: {e}", cli.display()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("rust-lwpe: ").to_string())
    }
}

fn read_clipboard() -> Result<String, String> {
    use std::io::Read;
    let mut child = Command::new("wl-paste")
        .args(["--no-newline"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Press Ctrl+V in the box above to paste (wl-paste not found).".to_string())?;
    let limit = presets::MAX_BASE64_BYTES + 1;
    let mut buf = Vec::new();
    let read_res = match child.stdout.take() {
        Some(stdout) => stdout.take(limit as u64).read_to_end(&mut buf),
        None => Ok(0),
    };
    if buf.len() > presets::MAX_BASE64_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("Clipboard data is too large (max {} KB).", presets::MAX_IMPORT_BYTES / 1024));
    }
    let status = child.wait().map_err(|_| "Could not read clipboard.".to_string())?;
    read_res.map_err(|_| "Could not read clipboard.".to_string())?;
    if !status.success() {
        return Err("Clipboard is empty or has no text.".into());
    }
    String::from_utf8(buf).map_err(|_| "Clipboard data is not valid UTF-8.".to_string())
}

#[derive(Clone, Debug, PartialEq)]
enum PresetModal {
    Save { name: String, error: String },
    Load { show_all: bool, for_wallpaper: String, entries: Vec<presets::LocalPreset>, selected: Option<(String, String)>, error: String },
    Share { text: String, error: String, status: String },
}

enum ModalOutcome {
    Keep,
    Close,
    Apply(Map<String, Value>),
}

/// Matches `src/playlist.rs::MAX_PRESET_NAME_BYTES` and `gui/src/presets.rs::MAX_NAME_BYTES`.
const MAX_PLAYLIST_PRESET_NAME_BYTES: usize = 200;

/// Wallpaper Engine playlist `settings.mode` values and labels.
const PLAYLIST_MODES: [(&str, &str); 6] = [
    ("timer", "On a timer"),
    ("daytime", "Time of day"),
    ("dayofweek", "Day of week"),
    ("daynight", "Day and night"),
    ("logon", "When logging in"),
    ("never", "Never"),
];

/// Wallpaper Engine `daynighttiming` and `daynightsource` values and labels, the default first.
const DAYNIGHT_TIMINGS: [(&str, &str); 3] = [("timer", "On a timer"), ("logon", "When logging in"), ("never", "Never")];
const DAYNIGHT_SOURCES: [(&str, &str); 3] = [("user", "Times below"), ("theme", "System theme"), ("location", "Coordinates (manual)")];

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// Wallpaper Engine playlist `settings.transition` values and labels, in its order. The 27 after
/// Random are ids `"0"` to `"26"` (`src/playlist.rs::TRANSITION_COUNT`).
const TRANSITIONS: [(&str, &str); 30] = [
    ("-2", "None (reduce flicker)"),
    ("none", "None"),
    ("random", "Random"),
    ("0", "Fade"),
    ("1", "Mosaic"),
    ("2", "Diffuse"),
    ("3", "Horizontal slide"),
    ("4", "Vertical slide"),
    ("5", "Horizontal fade"),
    ("6", "Vertical fade"),
    ("7", "Clouds"),
    ("8", "Burnt paper"),
    ("9", "Circular"),
    ("10", "Zipper"),
    ("11", "Door"),
    ("12", "Lines"),
    ("13", "Zoom"),
    ("14", "Drip"),
    ("15", "Pixelate"),
    ("16", "Bricks"),
    ("17", "Paint"),
    ("18", "Fade to black"),
    ("19", "Twister"),
    ("20", "Black hole"),
    ("21", "CRT"),
    ("22", "Radial wipe"),
    ("23", "Glass shatter"),
    ("24", "Bullets"),
    ("25", "Ice"),
    ("26", "Boilover"),
];

/// The transitions `transitionpool` picks from: every entry after None and Random.
const TRANSITION_EFFECTS: usize = TRANSITIONS.len() - 3;

/// Wallpaper Engine's `transitiontime` slider: 0 to 3000 ms in steps of 50, 1500 by default.
const MAX_TRANSITION_MS: u64 = 3000;
const DEFAULT_TRANSITION_MS: u64 = 1500;

/// Matches `src/playlist.rs::MAX_TRANSITION_POOL_ENTRIES`.
const MAX_TRANSITION_POOL_ENTRIES: usize = 64;

/// `settings.transitiontime` as the daemon reads it: clamped to the slider, 1500 when absent or not a number.
fn transition_ms(s: &Value) -> u64 {
    s["transitiontime"].as_f64().filter(|ms| ms.is_finite()).map_or(DEFAULT_TRANSITION_MS, |ms| ms.clamp(0.0, MAX_TRANSITION_MS as f64) as u64)
}

/// `settings.transition`; a playlist without one (or with an unknown one) switches without a transition.
fn playlist_transition(s: &Value) -> &'static str {
    TRANSITIONS.iter().find(|(v, _)| s["transition"].as_str() == Some(*v)).map_or("none", |(v, _)| *v)
}

/// `settings.transitionpool` as one flag per transition; without the array all are enabled.
fn transition_pool(s: &Value) -> [bool; TRANSITION_EFFECTS] {
    let Some(ids) = s["transitionpool"].as_array() else { return [true; TRANSITION_EFFECTS] };
    let mut on = [false; TRANSITION_EFFECTS];
    for id in ids.iter().take(MAX_TRANSITION_POOL_ENTRIES).filter_map(Value::as_str) {
        if let Some(i) = TRANSITIONS[3..].iter().position(|(v, _)| *v == id) {
            on[i] = true;
        }
    }
    on
}

/// Writes `settings.transitionpool` as Wallpaper Engine does: no key when all are enabled.
fn set_transition_pool(s: &mut Value, on: &[bool; TRANSITION_EFFECTS]) {
    if on.iter().all(|&b| b) {
        if let Some(settings) = s.as_object_mut() {
            settings.remove("transitionpool");
        }
    } else {
        s["transitionpool"] = TRANSITIONS[3..].iter().zip(on).filter(|(_, b)| **b).map(|((v, _), _)| Value::from(*v)).collect();
    }
}

/// The Transition drop-down, its time, and for Random the transitions it picks from.
fn transition_settings(ui: &mut egui::Ui, s: &mut Value) {
    let prev = playlist_transition(s);
    let mut value = prev;
    ui.horizontal(|ui| {
        let l = ui.label("Transition");
        egui::ComboBox::from_id_salt("pl_transition")
            .selected_text(TRANSITIONS.iter().find(|(v, _)| *v == prev).map_or("", |(_, text)| *text))
            .show_ui(ui, |ui| {
                for &(v, text) in &TRANSITIONS {
                    ui.selectable_value(&mut value, v, text);
                }
            })
            .response
            .labelled_by(l.id);
    });
    if value != prev {
        s["transition"] = value.into();
    }
    if matches!(value, "none" | "-2") {
        return;
    }
    let orig = transition_ms(s);
    let mut ms = orig;
    ui.horizontal(|ui| {
        let l = ui.label("Transition time");
        // Edits: a saved time off the 50 ms steps shows as it is instead of being rounded on open.
        let slider = egui::Slider::new(&mut ms, 0..=MAX_TRANSITION_MS).step_by(50.0).suffix(" ms").clamping(egui::SliderClamping::Edits);
        ui.add(slider).labelled_by(l.id);
    });
    if ms != orig {
        s["transitiontime"] = ms.into();
    }
    if value != "random" {
        return;
    }
    let was = transition_pool(s);
    let mut on = was;
    egui::CollapsingHeader::new("Random transitions").id_salt("pl_transition_pool").show(ui, |ui| {
        ui.horizontal(|ui| {
            if ui.button("Enable all").clicked() {
                on = [true; TRANSITION_EFFECTS];
            }
            if ui.button("Disable all").clicked() {
                on = [false; TRANSITION_EFFECTS];
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (flag, (_, text)) in on.iter_mut().zip(&TRANSITIONS[3..]) {
                ui.checkbox(flag, *text);
            }
        });
    });
    if on != was {
        set_transition_pool(s, &on);
    }
}

fn playlist_mode(raw: Option<&str>) -> &'static str {
    match raw {
        Some("daytime") => "daytime",
        Some("dayofweek") => "dayofweek",
        Some("daynight") => "daynight",
        Some("logon") => "logon",
        Some("never") => "never",
        _ => "timer",
    }
}

fn playlist_mode_label(mode: &str) -> &'static str {
    PLAYLIST_MODES.iter().find(|(k, _)| *k == mode).map_or("On a timer", |(_, label)| *label)
}

/// Inclusive `(start, end)` weekday range (`0` = Mon .. `6` = Sun) for item `idx`
/// across `count` items, matching Wallpaper Engine's `getDayOfWeekLabel` division.
fn dayofweek_range(count: usize, idx: usize) -> Option<(u8, u8)> {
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

fn dayofweek_label(count: usize, idx: usize) -> String {
    match dayofweek_range(count, idx) {
        Some((s, e)) if s == e => WEEKDAYS[s as usize].into(),
        Some((s, e)) => format!("{} - {}", WEEKDAYS[s as usize], WEEKDAYS[e as usize]),
        None => "Unused (max 7)".into(),
    }
}

enum PlaylistOp {
    Starts,
    Move(usize, usize),
    Remove(usize),
    Preset(usize, Option<String>),
    Night(usize, bool),
}

fn entry_preset(item: &Value) -> Option<&str> {
    item.get("preset")
        .and_then(Value::as_str)
        .filter(|s| presets::valid_preset_name(s) && s.len() <= MAX_PLAYLIST_PRESET_NAME_BYTES)
}

fn set_entry_preset(pl: &mut Value, index: usize, preset: Option<&str>) {
    let Some(item) = pl.get_mut("items").and_then(Value::as_array_mut).and_then(|arr| arr.get_mut(index)) else {
        return;
    };
    let next = preset.filter(|s| presets::valid_preset_name(s) && s.len() <= MAX_PLAYLIST_PRESET_NAME_BYTES);
    if let Some(name) = next {
        if let Some(file) = item.as_str().map(str::to_string) {
            *item = serde_json::json!({"file": file, "preset": name});
        } else if let Some(obj) = item.as_object_mut() {
            obj.insert("preset".into(), Value::String(name.to_string()));
        }
    } else if let Some(obj) = item.as_object_mut() {
        obj.remove("preset");
    }
}

fn entry_is_night(item: &Value) -> bool {
    item.get("tag").and_then(Value::as_str) == Some("night")
}

/// Wallpaper Engine marks night entries with `"tag": "night"`; day entries have no tag.
fn set_entry_night(pl: &mut Value, index: usize, night: bool) {
    let Some(item) = pl.get_mut("items").and_then(Value::as_array_mut).and_then(|arr| arr.get_mut(index)) else {
        return;
    };
    if !night {
        if let Some(obj) = item.as_object_mut() {
            obj.remove("tag");
        }
    } else if let Some(file) = item.as_str().map(str::to_string) {
        *item = serde_json::json!({"file": file, "tag": "night"});
    } else if let Some(obj) = item.as_object_mut() {
        obj.insert("tag".into(), "night".into());
    }
}

/// A drop-down over `options`; writes `settings[key]` when the choice changes and returns it.
fn setting_combo(ui: &mut egui::Ui, s: &mut Value, key: &str, label: &str, options: &[(&'static str, &str)]) -> &'static str {
    let prev = options.iter().find(|(v, _)| s[key].as_str() == Some(*v)).unwrap_or(&options[0]).0;
    let mut value = prev;
    let l = ui.label(label);
    egui::ComboBox::from_id_salt(key)
        .selected_text(options.iter().find(|(v, _)| *v == prev).map_or("", |(_, text)| *text))
        .show_ui(ui, |ui| {
            for &(v, text) in options {
                ui.selectable_value(&mut value, v, text);
            }
        })
        .response
        .labelled_by(l.id);
    if value != prev {
        s[key] = value.into();
    }
    value
}

/// The timer delay as hours and minutes; writes `settings.delay` (minutes) when it changes.
fn delay_editor(ui: &mut egui::Ui, s: &mut Value, label: egui::Id) {
    let orig = s["delay"].as_u64().unwrap_or(60).max(1);
    let (mut h, mut m) = (orig / 60, orig % 60);
    ui.add(egui::DragValue::new(&mut h).range(0..=168).suffix(" h")).labelled_by(label);
    ui.add(egui::DragValue::new(&mut m).range(0..=59).suffix(" min")).labelled_by(label);
    let mins = (h * 60 + m).max(1);
    if mins != orig {
        s["delay"] = mins.into();
    }
}

/// `HH:MM` for `settings[key]`, stored as minutes since midnight.
fn clock_editor(ui: &mut egui::Ui, s: &mut Value, key: &str, label: &str, default: u64) {
    let orig = s[key].as_u64().filter(|&m| m < 24 * 60).unwrap_or(default);
    let (mut h, mut m) = (orig / 60, orig % 60);
    ui.horizontal(|ui| {
        let l = ui.label(label);
        ui.add(egui::DragValue::new(&mut h).range(0..=23).custom_formatter(|v, _| format!("{:02}", v as u64))).labelled_by(l.id);
        ui.label(":");
        ui.add(egui::DragValue::new(&mut m).range(0..=59).custom_formatter(|v, _| format!("{:02}", v as u64))).labelled_by(l.id);
    });
    let mins = h * 60 + m;
    if mins != orig {
        s[key] = mins.into();
    }
}

/// Optional `settings.latitude` and `settings.longitude`: both are saved, or neither.
fn coordinates_editor(ui: &mut egui::Ui, s: &mut Value) {
    let degrees = |key: &str, limit: f64| s[key].as_f64().filter(|d| (-limit..=limit).contains(d));
    let saved = degrees("latitude", 90.0).zip(degrees("longitude", 180.0));
    let mut on = saved.is_some();
    ui.checkbox(&mut on, "Calculate from coordinates");
    let orig = saved.unwrap_or_default();
    let (mut lat, mut lon) = orig;
    if on {
        ui.horizontal(|ui| {
            let l = ui.label("Latitude");
            ui.add(egui::DragValue::new(&mut lat).speed(0.1).range(-90.0..=90.0).max_decimals(4)).labelled_by(l.id);
            let l = ui.label("Longitude");
            ui.add(egui::DragValue::new(&mut lon).speed(0.1).range(-180.0..=180.0).max_decimals(4)).labelled_by(l.id);
        });
        if saved.is_none() || (lat, lon) != orig {
            s["latitude"] = lat.into();
            s["longitude"] = lon.into();
        }
    } else if saved.is_some()
        && let Some(settings) = s.as_object_mut()
    {
        settings.remove("latitude");
        settings.remove("longitude");
    }
}

/// The settings only a Day and night playlist has.
fn daynight_settings(ui: &mut egui::Ui, s: &mut Value) {
    ui.horizontal(|ui| {
        if setting_combo(ui, s, "daynighttiming", "Change wallpaper within group", &DAYNIGHT_TIMINGS) == "timer" {
            let l = ui.label("every");
            delay_editor(ui, s, l.id);
        }
    });
    let source = ui
        .horizontal(|ui| {
            let source = setting_combo(ui, s, "daynightsource", "Determine day and night by", &DAYNIGHT_SOURCES);
            match source {
                "theme" => _ = info_tip(ui, "Night while the system prefers a dark theme, day while it prefers light. Day also when the system states no preference."),
                "location" => _ = info_tip(ui, "Sunrise and sunset are calculated from the coordinates you enter here; your location is not asked from the system. Without coordinates it stays day."),
                _ => {}
            }
            source
        })
        .inner;
    if source == "location" {
        coordinates_editor(ui, s);
    }
    if source == "user" {
        clock_editor(ui, s, "sunrise", "Sunrise", 7 * 60);
        clock_editor(ui, s, "sunset", "Sunset", 20 * 60);
    }
}

struct App {
    cli: PathBuf,
    pending: Option<Receiver<Result<(), String>>>,
    items: Vec<Item>,
    status: Status,
    settings: Settings,
    media_blocklist_text: String,
    show_settings: bool,
    show_playlists: bool,
    show_profiles: bool,
    playlists_dir: PathBuf,
    playlist_names: Vec<String>,
    profiles_dir: PathBuf,
    wallpapers_dir: PathBuf,
    profile_entries: Vec<profiles::LocalProfile>,
    profile_selected: Option<String>,
    profile_name: String,
    profile_error: String,
    presets_dir: PathBuf,
    preset_modal: Option<PresetModal>,
    /// The playlist open in the Playlists window: its name and Wallpaper Engine JSON.
    editing: Option<(String, Value)>,
    new_name: String,
    metas: HashMap<String, filter::ItemMeta>,
    filter: filter::Filter,
    selected: Option<String>,
    play_on: Option<String>,
    props: Vec<Prop>,
    values: HashMap<String, Value>,
    thumbs: HashMap<String, egui::TextureHandle>,
    rx: Receiver<(String, egui::ColorImage)>,
    res_rx: Receiver<(String, Option<filter::ResolutionInfo>)>,
    audio_sources: Vec<String>,
    audio_sources_rx: Option<Receiver<Vec<String>>>,
    audio_sources_loaded: bool,
    pick: Option<Receiver<Option<PathBuf>>>,
    prop_pick: Option<(String, Receiver<Option<PathBuf>>)>,
    sinks: Vec<String>,
    sinks_rx: Option<Receiver<Vec<String>>>,
    sinks_loaded: bool,
    children: Vec<Child>,
    font_chars: HashSet<char>,
    font_files: Vec<(String, u32)>,
    message: String,
    polled: Instant,
    /// The saved keys in use; `settings.keys` is the copy the Settings window edits.
    keys: keys::Keymap,
    queued: Vec<Action>,
    /// The slider the user went inside with Enter.
    inside: Option<egui::Id>,
    sliders: HashSet<egui::Id>,
    /// Per area: the widget Tab focuses and the area's screen rect, from the last frame.
    areas: [Option<(egui::Id, egui::Rect)>; 8],
    /// Rect of the second toolbar row (metadata filters and sort), kept separate so it never overlaps Start.
    filter_extra_rect: Option<egui::Rect>,
    /// Open windows' layers per area, kept apart from the top-bar button that opens them.
    windows: Vec<(usize, egui::LayerId)>,
    /// The action waiting for a key press in Settings > Controls.
    capturing: Option<Action>,
    /// The entry of `settings.hotkeys` waiting for its keys in Settings > Global hotkeys.
    capturing_hotkey: Option<usize>,
    /// The last input was a key, so the focused widget gets a ring; a click hides it.
    by_keys: bool,
    /// A split line being moved in Settings > Displays, and where to: the daemon is told once it is let go.
    moving_split: Option<(String, f64)>,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let mut app = Self::with_cli(cli_path());
        app.reload(ctx);
        app
    }

    fn with_cli(cli: PathBuf) -> Self {
        let settings = Settings::from_json(&model::read_json(&model::config_dir().join("settings.json")));
        Self {
            cli,
            pending: None,
            items: vec![],
            status: Status::default(),
            keys: settings.keys.clone(),
            media_blocklist_text: settings.media_blocklist.join(", "),
            settings,
            show_settings: false,
            show_playlists: false,
            show_profiles: false,
            playlists_dir: model::playlists_dir(),
            playlist_names: vec![],
            profiles_dir: profiles::profiles_dir(),
            wallpapers_dir: profiles::wallpapers_dir(),
            profile_entries: vec![],
            profile_selected: None,
            profile_name: String::new(),
            profile_error: String::new(),
            presets_dir: presets::presets_dir(),
            preset_modal: None,
            editing: None,
            new_name: String::new(),
            metas: HashMap::new(),
            filter: filter::Filter::default(),
            selected: None,
            play_on: None,
            props: vec![],
            values: HashMap::new(),
            thumbs: HashMap::new(),
            rx: channel().1,
            res_rx: channel().1,
            audio_sources: vec![],
            audio_sources_rx: None,
            audio_sources_loaded: false,
            pick: None,
            prop_pick: None,
            sinks: vec![],
            sinks_rx: None,
            sinks_loaded: false,
            children: vec![],
            font_chars: HashSet::new(),
            font_files: vec![],
            message: String::new(),
            polled: Instant::now(),
            queued: vec![],
            inside: None,
            sliders: HashSet::new(),
            areas: [None; 8],
            filter_extra_rect: None,
            windows: Vec::new(),
            capturing: None,
            capturing_hotkey: None,
            by_keys: false,
            moving_split: None,
        }
    }

    fn cli(&self, args: &[&str]) -> Result<String, String> {
        run_cli(&self.cli, args)
    }

    /// Loading a wallpaper can take seconds, so `play` runs off the UI thread; `update` picks up the result.
    fn cli_bg(&mut self, ctx: &egui::Context, cmds: Vec<Vec<String>>) {
        let (tx, rx) = channel();
        let (cli, ctx) = (self.cli.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(cmds.iter().try_for_each(|args| run_cli(&cli, &args.iter().map(String::as_str).collect::<Vec<_>>()).map(drop)));
            ctx.request_repaint();
        });
        self.pending = Some(rx);
    }

    fn report(&mut self, r: Result<(), String>) {
        self.message = r.err().unwrap_or_default();
    }

    fn refresh_status(&mut self) {
        self.status = model::parse_status(self.cli(&["status", "--json"]).ok().as_deref());
    }

    fn reload(&mut self, ctx: &egui::Context) {
        match self.cli(&["list", "--json"]) {
            Ok(out) => {
                self.items = model::parse_items(&out);
                self.message.clear();
            }
            Err(e) => self.message = e,
        }
        let todo = self.items.iter().filter(|i| !self.thumbs.contains_key(&i.id)).map(|i| (i.id.clone(), i.path.clone())).collect();
        self.rx = spawn_thumbs(todo, ctx.clone());
        let mut next_metas = HashMap::with_capacity(self.items.len());
        let mut res_todo = Vec::new();
        for i in &self.items {
            let mut meta = filter::ItemMeta::from_dir(&i.path);
            if let Some(prev) = self.metas.get(&i.id)
                && prev.modified == meta.modified
                && prev.resolution_done
            {
                meta.resolution = prev.resolution;
                meta.resolution_done = true;
            } else {
                res_todo.push((i.id.clone(), i.path.clone(), i.kind.clone()));
            }
            next_metas.insert(i.id.clone(), meta);
        }
        self.metas = next_metas;
        self.res_rx = spawn_resolutions(res_todo, ctx.clone());
        let titles: String = self.items.iter().map(|i| i.title.as_str()).collect();
        load_fallback_fonts(ctx, &titles, &mut self.font_chars, &mut self.font_files);
        self.refresh_status();
    }

    fn start(&mut self) -> Result<(), String> {
        self.refresh_status();
        if self.status.running {
            return Ok(());
        }
        let log = log_path();
        let _ = std::fs::create_dir_all(log.parent().unwrap());
        let err = std::fs::OpenOptions::new().create(true).append(true).open(&log).map(Stdio::from).unwrap_or(Stdio::null());
        let mut cmd = match std::env::var_os("APPIMAGE") {
            Some(a) => Command::new(a),
            None => Command::new(&self.cli),
        };
        let mut child = cmd
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("cannot start daemon: {e}"))?;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if let Ok(Some(st)) = child.try_wait() {
                return Err(format!("daemon exited ({st}); see {}", log.display()));
            }
            self.refresh_status();
            if self.status.running {
                self.children.push(child);
                return Ok(());
            }
        }
        self.children.push(child);
        Err(format!("daemon did not answer within 5 s; see {}", log.display()))
    }

    fn stop(&mut self) -> Result<(), String> {
        self.cli(&["quit"])?;
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            self.refresh_status();
            if !self.status.running {
                return Ok(());
            }
        }
        Err("daemon did not stop".into())
    }

    fn play(&mut self, ctx: &egui::Context, id: &str) -> Result<(), String> {
        self.start()?;
        let screen = self.play_on.clone().filter(|n| self.status.own_screens().contains(&n.as_str()));
        self.cli_bg(ctx, vec![play_args(id, screen.as_deref())]);
        Ok(())
    }

    fn play_in_window(&mut self, id: &str, kind: &str) -> Result<(), String> {
        if !can_play_in_window(kind) {
            return Err(format!("{kind} wallpapers cannot play in a window."));
        }
        let bin = match std::env::var_os("APPIMAGE") {
            Some(a) => PathBuf::from(a),
            None => self.cli.clone(),
        };
        let child = play_in_window_command(&bin, id)
            .spawn()
            .map_err(|e| format!("cannot play in window: {e}"))?;
        self.children.push(child);
        Ok(())
    }

    /// Whether the wallpaper already shows on the Play on screen.
    fn playing_here(&self, id: &str) -> bool {
        match self.play_on.as_deref().and_then(|n| self.status.screens.iter().find(|s| s.name == n)) {
            Some(s) => s.playing.as_deref() == Some(id),
            None => self.status.playing.as_deref() == Some(id),
        }
    }

    fn toggle(&mut self, ctx: &egui::Context) -> Result<(), String> {
        if self.status.running {
            return self.stop();
        }
        self.start()?;
        match self.selected.clone() {
            Some(id) if self.status.playing.is_none() => self.play(ctx, &id),
            _ => Ok(()),
        }
    }

    fn select(&mut self, ctx: &egui::Context, id: &str) {
        let Some(item) = self.items.iter().find(|i| i.id == id) else { return };
        if self.selected.as_deref() != Some(id) {
            self.preset_modal = None;
        }
        self.props = model::wallpaper_props(&item.path);
        let position = model::shapes_differ(item.aspect, self.status.size_of(self.play_on.as_deref()));
        self.props.splice(0..0, model::layout_props(&item.kind, item.sound, item.mouse, item.particles, item.audio, position, item.align));
        self.values = model::merged_values(&self.props, &model::read_json(&model::props_path(id)));
        self.selected = Some(id.to_string());
        let mut labels = String::new();
        for p in &self.props {
            labels += &p.label;
            if let Kind::Combo(options) = &p.kind {
                options.iter().for_each(|(l, _)| labels += l);
            }
        }
        load_fallback_fonts(ctx, &labels, &mut self.font_chars, &mut self.font_files);
    }

    fn reload_playing(&mut self, ctx: &egui::Context, id: &str) {
        self.select(ctx, id);
        let own = self.status.own_playing(id);
        let cmds: Vec<Vec<String>> = if own.is_empty() { vec![play_args(id, None)] } else { own.into_iter().map(|n| play_args(id, Some(n))).collect() };
        if self.status.plays(id) {
            self.cli_bg(ctx, cmds);
        }
    }

    fn save_props(&mut self, ctx: &egui::Context, reset: bool) -> Result<(), String> {
        let Some(id) = self.selected.clone() else { return Ok(()) };
        let path = model::props_path(&id);
        let ov = if reset { Value::Null } else { model::overrides(&self.props, &self.values) };
        if ov.as_object().is_none_or(|m| m.is_empty()) {
            let _ = std::fs::remove_file(&path);
        } else {
            model::write_json(&path, &ov).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
        }
        self.reload_playing(ctx, &id);
        Ok(())
    }

    fn apply_preset(&mut self, ctx: &egui::Context, preset: &Map<String, Value>) -> Result<(), String> {
        let Some(id) = self.selected.clone() else {
            return Err("No wallpaper selected.".into());
        };
        presets::apply_preset_to_file(&model::props_path(&id), &self.props, preset)?;
        self.reload_playing(ctx, &id);
        Ok(())
    }

    fn preset_window(&mut self, ctx: &egui::Context) {
        let Some(wp_id) = self.selected.clone() else {
            self.preset_modal = None;
            return;
        };
        let Some(mut modal) = self.preset_modal.take() else { return };
        let (title, width, resizable) = match &modal {
            PresetModal::Save { .. } => ("Save Local Preset", 360.0, false),
            PresetModal::Load { .. } => ("Load Local Preset", 380.0, true),
            PresetModal::Share { .. } => ("Share Preset", 480.0, true),
        };
        let mut open = true;
        let mut outcome = ModalOutcome::Keep;
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(resizable)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(width)
            .show(ctx, |ui| match &mut modal {
                PresetModal::Save { name, error } => {
                    let mut submit = false;
                    ui.horizontal(|ui| {
                        let l = ui.label("Name");
                        let r = ui.add(egui::TextEdit::singleline(name).desired_width(240.0)).labelled_by(l.id);
                        submit = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    });
                    ui.label(egui::RichText::new("If a preset with the same name exists already, it will be overwritten.").small().weak());
                    if !error.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, error.as_str());
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        let can_save = !name.trim().is_empty();
                        let save_clicked = ui.add_enabled(can_save, egui::Button::new("Save")).clicked();
                        if save_clicked || (submit && can_save) {
                            let ov = presets::current_overrides_map(&self.props, &self.values);
                            match presets::save_preset(&self.presets_dir, &wp_id, name, &ov) {
                                Ok(_) => outcome = ModalOutcome::Close,
                                Err(e) => *error = e,
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            outcome = ModalOutcome::Close;
                        }
                    });
                }
                PresetModal::Load { show_all, for_wallpaper, entries, selected, error } => {
                    let prev_show_all = *show_all;
                    ui.checkbox(show_all, "Show all");
                    if *show_all != prev_show_all || (!*show_all && *for_wallpaper != wp_id) {
                        *for_wallpaper = wp_id.clone();
                        *entries = if *show_all {
                            presets::list_all_presets(&self.presets_dir)
                        } else {
                            presets::list_presets(&self.presets_dir, &wp_id)
                        };
                    }
                    if selected.as_ref().is_some_and(|sel| !entries.iter().any(|p| p.wallpaper == sel.0 && p.name == sel.1)) {
                        *selected = None;
                    }
                    let mut load_target = None;
                    egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                        if entries.is_empty() {
                            let empty = if *show_all {
                                "No local presets saved yet."
                            } else {
                                "You have not created any presets for this wallpaper yet."
                            };
                            ui.label(egui::RichText::new(empty).weak());
                        }
                        for p in entries.iter() {
                            let is_sel = selected.as_ref().is_some_and(|sel| sel.0 == p.wallpaper && sel.1 == p.name);
                            let label = if *show_all {
                                format!("{}  ({})", p.name, self.title_of(&p.wallpaper))
                            } else {
                                p.name.clone()
                            };
                            let r = ui.selectable_label(is_sel, label);
                            if r.clicked() {
                                *selected = Some((p.wallpaper.clone(), p.name.clone()));
                                error.clear();
                            }
                            if r.double_clicked() {
                                load_target = Some((p.wallpaper.clone(), p.name.clone()));
                            }
                        }
                    });
                    if !error.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, error.as_str());
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        let has_sel = selected.is_some();
                        if ui.add_enabled(has_sel, egui::Button::new("Delete")).clicked()
                            && let Some((wp, name)) = selected.clone()
                        {
                            match presets::delete_preset(&self.presets_dir, &wp, &name) {
                                Ok(()) => {
                                    entries.retain(|p| !(p.wallpaper == wp && p.name == name));
                                    *selected = None;
                                    error.clear();
                                }
                                Err(e) => *error = e,
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                outcome = ModalOutcome::Close;
                            }
                            if ui.add_enabled(has_sel, egui::Button::new("OK")).clicked() {
                                load_target = selected.clone();
                            }
                        });
                    });
                    if let Some((wp, name)) = load_target {
                        match presets::load_preset(&self.presets_dir, &wp, &name) {
                            Ok(preset) => outcome = ModalOutcome::Apply(preset.properties),
                            Err(e) => *error = e,
                        }
                    }
                }
                PresetModal::Share { text, error, status } => {
                    ui.label(
                        egui::RichText::new(
                            "Back up or share this wallpaper's options as JSON. Paste JSON or Base64 below and press OK to apply it.",
                        )
                        .small(),
                    );
                    egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::multiline(text)
                                .code_editor()
                                .desired_rows(12)
                                .desired_width(f32::INFINITY),
                        );
                        if resp.changed() {
                            status.clear();
                            if text.len() > presets::MAX_BASE64_BYTES {
                                *error = format!("Preset data is too large (max {} KB).", presets::MAX_IMPORT_BYTES / 1024);
                            } else {
                                let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
                                if trimmed.is_empty() {
                                    error.clear();
                                } else if trimmed.starts_with('{') {
                                    *error = presets::parse_preset_json(trimmed).err().unwrap_or_default();
                                } else {
                                    let decoded = presets::parse_preset_base64(trimmed).and_then(|m| presets::format_preset_json(&m));
                                    match decoded {
                                        Ok(pretty) => {
                                            *text = pretty;
                                            error.clear();
                                            *status = "Decoded Base64 preset.".into();
                                        }
                                        Err(_) => {
                                            *error = presets::parse_preset_import(text).err().unwrap_or_default();
                                        }
                                    }
                                }
                            }
                        }
                    });
                    if !error.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, error.as_str());
                    } else if !status.is_empty() {
                        ui.label(egui::RichText::new(status.as_str()).small().weak());
                    }
                    ui.horizontal(|ui| {
                        ui.label("JSON");
                        if ui.button("Copy").clicked() {
                            match presets::parse_preset_json(text).and_then(|m| presets::format_preset_json(&m)) {
                                Ok(pretty) => {
                                    ctx.copy_text(pretty);
                                    error.clear();
                                    *status = "Copied JSON.".into();
                                }
                                Err(e) => {
                                    *error = e;
                                    status.clear();
                                }
                            }
                        }
                        if ui.button("Paste").clicked() {
                            match read_clipboard().and_then(|c| presets::parse_preset_json(&c)).and_then(|m| presets::format_preset_json(&m)) {
                                Ok(pretty) => {
                                    *text = pretty;
                                    error.clear();
                                    *status = "Pasted JSON.".into();
                                }
                                Err(e) => {
                                    *error = e;
                                    status.clear();
                                }
                            }
                        }
                    });
                    ui.separator();
                    ui.label(
                        egui::RichText::new("If JSON formatting breaks when shared online, use Base64 Copy and Paste instead.")
                            .small()
                            .weak(),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Base64");
                        if ui.button("Copy").clicked() {
                            match presets::parse_preset_json(text).and_then(|m| presets::encode_preset_base64(&m)) {
                                Ok(b64) => {
                                    ctx.copy_text(b64);
                                    error.clear();
                                    *status = "Copied Base64.".into();
                                }
                                Err(e) => {
                                    *error = e;
                                    status.clear();
                                }
                            }
                        }
                        if ui.button("Paste").clicked() {
                            match read_clipboard().and_then(|c| presets::parse_preset_base64(&c)).and_then(|m| presets::format_preset_json(&m)) {
                                Ok(pretty) => {
                                    *text = pretty;
                                    error.clear();
                                    *status = "Pasted Base64.".into();
                                }
                                Err(e) => {
                                    *error = e;
                                    status.clear();
                                }
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                outcome = ModalOutcome::Close;
                            }
                            let can_apply = error.is_empty() && !text.trim().is_empty();
                            if ui.add_enabled(can_apply, egui::Button::new("OK")).clicked() {
                                match presets::parse_preset_import(text) {
                                    Ok(map) => outcome = ModalOutcome::Apply(map),
                                    Err(e) => {
                                        *error = e;
                                        status.clear();
                                    }
                                }
                            }
                        });
                    });
                }
            });
        if !open {
            return;
        }
        match outcome {
            ModalOutcome::Keep => self.preset_modal = Some(modal),
            ModalOutcome::Close => {}
            ModalOutcome::Apply(map) => {
                if let Err(e) = self.apply_preset(ctx, &map) {
                    match &mut modal {
                        PresetModal::Save { error, .. }
                        | PresetModal::Load { error, .. }
                        | PresetModal::Share { error, .. } => *error = e,
                    }
                    self.preset_modal = Some(modal);
                }
            }
        }
    }

    fn playlist_file(&self, name: &str) -> PathBuf {
        self.playlists_dir.join(format!("{name}.json"))
    }

    fn new_playlist(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if !model::valid_name(name) {
            return Err(format!("{name:?} cannot be a playlist name"));
        }
        if self.playlist_file(name).exists() {
            return Err(format!("a playlist named {name} already exists"));
        }
        self.editing = Some((name.to_string(), model::new_playlist(name)));
        self.write_playlist()
    }

    fn write_playlist(&mut self) -> Result<(), String> {
        let Some((name, pl)) = &self.editing else { return Ok(()) };
        let path = self.playlist_file(name);
        model::write_json(&path, pl).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
        self.playlist_names = model::playlist_names(&self.playlists_dir);
        Ok(())
    }

    fn delete_playlist(&mut self) {
        if let Some((name, _)) = self.editing.take() {
            let _ = std::fs::remove_file(self.playlist_file(&name));
        }
        self.playlist_names = model::playlist_names(&self.playlists_dir);
    }

    /// Save, and restart the playlist on the screens following it so they pick up the change.
    fn save_playlist(&mut self, ctx: &egui::Context) -> Result<(), String> {
        self.write_playlist()?;
        let Some((name, _)) = &self.editing else { return Ok(()) };
        let cmds: Vec<Vec<String>> = self.status.own_following(name).into_iter().map(|n| playlist_args(name, Some(n))).collect();
        if !cmds.is_empty() {
            self.cli_bg(ctx, cmds);
        }
        Ok(())
    }

    fn play_playlist(&mut self, ctx: &egui::Context) -> Result<(), String> {
        self.write_playlist()?;
        let Some(name) = self.editing.as_ref().map(|e| e.0.clone()) else { return Ok(()) };
        self.start()?;
        let screen = self.play_on.clone().filter(|n| self.status.own_screens().contains(&n.as_str()));
        self.cli_bg(ctx, vec![playlist_args(&name, screen.as_deref())]);
        Ok(())
    }

    fn playlists_window(&mut self, ctx: &egui::Context) {
        if !self.show_playlists {
            return;
        }
        let mut open = true;
        let mut action: Option<Result<(), String>> = None;
        let mut first = None;
        let win = egui::Window::new("Playlists").open(&mut open).anchor(egui::Align2::RIGHT_TOP, [-8.0, 8.0]).default_width(490.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let l = ui.label("Playlist");
                let current = self.editing.as_ref().map(|e| e.0.clone());
                let mut pick = None;
                let r = egui::ComboBox::from_id_salt("playlist")
                    .selected_text(current.clone().unwrap_or_else(|| "None".into()))
                    .show_ui(ui, |ui| {
                        for n in &self.playlist_names {
                            if ui.selectable_label(current.as_ref() == Some(n), n).clicked() {
                                pick = Some(n.clone());
                            }
                        }
                    })
                    .response
                    .labelled_by(l.id);
                first = Some(r.id);
                if let Some(n) = pick {
                    self.editing = Some((n.clone(), model::read_json(&self.playlist_file(&n))));
                }
                if ui.add_enabled(current.is_some(), egui::Button::new("Delete")).clicked() {
                    self.delete_playlist();
                }
            });
            ui.horizontal(|ui| {
                let l = ui.label("New playlist");
                ui.add(egui::TextEdit::singleline(&mut self.new_name).desired_width(160.0)).labelled_by(l.id);
                if ui.add_enabled(!self.new_name.trim().is_empty(), egui::Button::new("Create")).clicked() {
                    let name = std::mem::take(&mut self.new_name);
                    action = Some(self.new_playlist(&name));
                }
            });
            let selected = self.selected.as_ref().and_then(|id| self.items.iter().find(|i| &i.id == id)).map(|i| (i.path.clone(), i.supported));
            let titles: HashMap<String, String> = self.items.iter().map(|i| (i.id.clone(), i.title.clone())).collect();
            let presets_dir = self.presets_dir.clone();
            let Some((_, pl)) = &mut self.editing else { return };
            ui.separator();
            let s = &mut pl["settings"];
            let prev_mode = playlist_mode(s["mode"].as_str());
            let mut mode = prev_mode;
            ui.horizontal(|ui| {
                let l = ui.label("Change wallpaper");
                egui::ComboBox::from_id_salt("pl_mode")
                    .selected_text(playlist_mode_label(mode))
                    .show_ui(ui, |ui| {
                        for (val, label) in PLAYLIST_MODES {
                            ui.selectable_value(&mut mode, val, label);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                if mode == "timer" {
                    delay_editor(ui, s, l.id);
                }
            });
            if mode != prev_mode {
                s["mode"] = mode.into();
            }
            if mode == "daynight" {
                daynight_settings(ui, s);
            }
            if matches!(mode, "timer" | "logon" | "never" | "daynight") {
                let was_random = s["order"].as_str().unwrap_or("random") == "random";
                let mut random = was_random;
                ui.horizontal(|ui| {
                    let l = ui.label("Order");
                    ui.radio_value(&mut random, true, "Random").labelled_by(l.id);
                    ui.radio_value(&mut random, false, "In order").labelled_by(l.id);
                });
                if random != was_random {
                    s["order"] = if random { "random" } else { "sorted" }.into();
                }
            }
            if matches!(mode, "timer" | "daytime" | "dayofweek" | "daynight") {
                let was_uop = s["updateonpause"].as_bool().unwrap_or(false);
                let mut update_on_pause = was_uop;
                ui.checkbox(&mut update_on_pause, "Allow wallpaper to change while paused");
                if update_on_pause != was_uop {
                    s["updateonpause"] = update_on_pause.into();
                }
            }
            let was_vs = s["videosequence"].as_bool().unwrap_or(false);
            let mut video_sequence = was_vs;
            ui.checkbox(&mut video_sequence, "Change when video ends");
            if video_sequence != was_vs {
                s["videosequence"] = video_sequence.into();
            }
            transition_settings(ui, s);
            ui.separator();
            let mut st = model::starts(pl);
            let n = st.len();
            let mut op: Option<PlaylistOp> = None;
            egui::Grid::new("pl_items").num_columns(4).striped(true).show(ui, |ui| {
                for i in 0..n {
                    let id = model::entry_id(&pl["items"][i]);
                    ui.horizontal(|ui| {
                        ui.set_width(150.0);
                        ui.add(egui::Label::new(titles.get(&id).unwrap_or(&id)).truncate());
                    });
                    let cur_preset = entry_preset(&pl["items"][i]).map(str::to_string);
                    let available: Vec<String> = presets::list_presets(&presets_dir, &id)
                        .into_iter()
                        .map(|p| p.name)
                        .filter(|name| name.len() <= MAX_PLAYLIST_PRESET_NAME_BYTES)
                        .collect();
                    let label = match &cur_preset {
                        Some(name) if available.contains(name) => name.clone(),
                        Some(name) => format!("{name} (missing)"),
                        None => "Default".into(),
                    };
                    let mut picked: Option<Option<String>> = None;
                    egui::ComboBox::from_id_salt(("pl_preset", i))
                        .width(105.0)
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(cur_preset.is_none(), "Default").clicked() {
                                picked = Some(None);
                            }
                            for name in &available {
                                if ui.selectable_label(cur_preset.as_deref() == Some(name.as_str()), name).clicked() {
                                    picked = Some(Some(name.clone()));
                                }
                            }
                        });
                    if let Some(next) = picked
                        && next != cur_preset
                    {
                        op = Some(PlaylistOp::Preset(i, next));
                    }
                    match mode {
                        "daytime" => {
                            if i == 0 {
                                ui.label("From 00:00");
                            } else {
                                let (lo, hi) = (st[i - 1] + 5, st.get(i + 1).map_or(1435, |x| x - 5));
                                let mut m = st[i] as f64;
                                ui.horizontal(|ui| {
                                    ui.label("From");
                                    ui.add(
                                        egui::DragValue::new(&mut m)
                                            .range(lo as f64..=hi.max(lo) as f64)
                                            .custom_formatter(|v, _| format!("{:02}:{:02}", v as u32 / 60, v as u32 % 60))
                                            .custom_parser(|t| t.split_once(':').and_then(|(h, m)| Some(h.trim().parse::<f64>().ok()? * 60.0 + m.trim().parse::<f64>().ok()?))),
                                    );
                                });
                                let m = (m as u32) / 5 * 5;
                                if m != st[i] {
                                    st[i] = m;
                                    op = Some(PlaylistOp::Starts);
                                }
                            }
                        }
                        "dayofweek" => {
                            ui.label(dayofweek_label(n, i));
                        }
                        "daynight" => {
                            let was_night = entry_is_night(&pl["items"][i]);
                            let mut night = was_night;
                            egui::ComboBox::from_id_salt(("pl_tag", i))
                                .width(60.0)
                                .selected_text(if night { "Night" } else { "Day" })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut night, false, "Day");
                                    ui.selectable_value(&mut night, true, "Night");
                                });
                            if night != was_night {
                                op = Some(PlaylistOp::Night(i, night));
                            }
                        }
                        _ => {
                            ui.label("");
                        }
                    }
                    ui.horizontal(|ui| {
                        if ui.add_enabled(i > 0, egui::Button::new("Up")).clicked() {
                            op = Some(PlaylistOp::Move(i, i - 1));
                        }
                        if ui.add_enabled(i + 1 < n, egui::Button::new("Down")).clicked() {
                            op = Some(PlaylistOp::Move(i, i + 1));
                        }
                        if ui.button("Remove").clicked() {
                            op = Some(PlaylistOp::Remove(i));
                        }
                    });
                    ui.end_row();
                }
            });
            match op {
                Some(PlaylistOp::Starts) => model::set_starts(pl, &st),
                Some(PlaylistOp::Remove(i)) => model::remove_entry(pl, i),
                Some(PlaylistOp::Move(i, j)) => model::move_entry(pl, i, j),
                Some(PlaylistOp::Preset(i, preset)) => set_entry_preset(pl, i, preset.as_deref()),
                Some(PlaylistOp::Night(i, night)) => set_entry_night(pl, i, night),
                None => {}
            }
            if n == 0 {
                ui.label("Empty. Select a wallpaper in the grid, then add it.");
            }
            let week_full = mode == "dayofweek" && n >= 7;
            if mode == "dayofweek" && n > 7 {
                ui.label("Day of week supports up to 7 wallpapers; extra items are unused.");
            }
            let add = ui.add_enabled(!week_full && selected.as_ref().is_some_and(|s| s.1), egui::Button::new("Add selected wallpaper"));
            if add.clicked()
                && let Some((path, _)) = &selected
            {
                model::add_entry(pl, path);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    action = Some(self.save_playlist(ctx));
                }
                if ui.add_enabled(n > 0, egui::Button::new("Play playlist")).clicked() {
                    action = Some(self.play_playlist(ctx));
                }
            });
        });
        self.show_playlists = open;
        if let (Some(w), Some(id), Some((_, button))) = (win, first, self.areas[PLAYLISTS]) {
            self.areas[PLAYLISTS] = Some((id, button));
            self.windows.push((PLAYLISTS, w.response.layer_id));
        }
        if let Some(r) = action {
            self.report(r);
        }
    }

    fn toggle_profiles(&mut self, show: bool) {
        self.show_profiles = show;
        self.profile_error.clear();
        if show {
            self.profile_entries = profiles::list_profiles(&self.profiles_dir);
        }
    }

    fn save_current_profile(&mut self, name: &str) -> Result<(), String> {
        let (displays, screens, playlists) = if self.status.running && !self.status.screens.is_empty() {
            profiles::capture_from_status(&self.status.screens)
        } else {
            let settings_displays = profiles::read_json_bounded(&model::config_dir().join("settings.json"))?
                .get("displays")
                .cloned()
                .unwrap_or(Value::Null);
            let state_dir = log_path().parent().map(Path::to_path_buf).unwrap_or_default();
            let screens_json = profiles::read_json_bounded(&state_dir.join("screens.json"))?;
            let playlists_json = profiles::read_json_bounded(&state_dir.join("playlists.json"))?;
            profiles::capture_from_saved(&settings_displays, &screens_json, &playlists_json)
        };
        let saved = profiles::save_profile(&self.profiles_dir, &self.wallpapers_dir, name, &displays, &screens, &playlists)?;
        self.profile_entries = profiles::list_profiles(&self.profiles_dir);
        self.profile_selected = Some(saved.name);
        Ok(())
    }

    fn load_profile_cmd(&mut self, ctx: &egui::Context, name: &str) -> Result<(), String> {
        let profile = profiles::load_profile(&self.profiles_dir, name)?;
        profiles::restore_options(&self.wallpapers_dir, &profile.options)?;
        if let Some(id) = self.selected.clone()
            && profile.options.contains_key(&id)
        {
            self.select(ctx, &id);
        }
        self.start()?;
        self.cli_bg(ctx, vec![profile_args(name)]);
        Ok(())
    }

    fn profiles_window(&mut self, ctx: &egui::Context) {
        if !self.show_profiles {
            return;
        }
        let mut open = true;
        let mut load_name = None;
        let mut action: Option<Result<(), String>> = None;
        egui::Window::new("Profiles")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::RIGHT_TOP, [-8.0, 56.0])
            .default_width(360.0)
            .show(ctx, |ui| {
                let mut submit = false;
                ui.horizontal(|ui| {
                    let l = ui.label("Name");
                    let r = ui.add(egui::TextEdit::singleline(&mut self.profile_name).desired_width(190.0)).labelled_by(l.id);
                    submit = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let can_save = !self.profile_name.trim().is_empty();
                    if ui.add_enabled(can_save, egui::Button::new("Save current")).clicked() || (submit && can_save) {
                        let name = self.profile_name.clone();
                        match self.save_current_profile(&name) {
                            Ok(()) => {
                                self.profile_name.clear();
                                self.profile_error.clear();
                            }
                            Err(e) => self.profile_error = e,
                        }
                    }
                });
                ui.label(
                    egui::RichText::new("Saves the current display layout, wallpapers, playlists, and wallpaper options. An existing name is overwritten.")
                        .small()
                        .weak(),
                );
                ui.separator();
                if self.profile_selected.as_ref().is_some_and(|sel| !self.profile_entries.iter().any(|p| &p.name == sel)) {
                    self.profile_selected = None;
                }
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                    if self.profile_entries.is_empty() {
                        ui.label(egui::RichText::new("You have not created any profiles yet.").weak());
                    }
                    for p in &self.profile_entries {
                        let is_sel = self.profile_selected.as_deref() == Some(p.name.as_str());
                        let label = format!("{}  ({})", p.name, profiles::summary(p));
                        let r = ui.selectable_label(is_sel, label);
                        if r.clicked() {
                            self.profile_selected = Some(p.name.clone());
                            self.profile_error.clear();
                        }
                        if r.double_clicked() {
                            load_name = Some(p.name.clone());
                        }
                    }
                });
                if !self.profile_error.is_empty() {
                    ui.colored_label(ui.visuals().error_fg_color, self.profile_error.as_str());
                }
                ui.separator();
                ui.horizontal(|ui| {
                    let has_sel = self.profile_selected.is_some();
                    if ui.add_enabled(has_sel, egui::Button::new("Delete")).clicked()
                        && let Some(name) = self.profile_selected.clone()
                    {
                        match profiles::delete_profile(&self.profiles_dir, &name) {
                            Ok(()) => {
                                self.profile_entries.retain(|p| p.name != name);
                                self.profile_selected = None;
                                self.profile_error.clear();
                            }
                            Err(e) => self.profile_error = e,
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            self.show_profiles = false;
                        }
                        if ui.add_enabled(has_sel, egui::Button::new("Load")).clicked() {
                            load_name = self.profile_selected.clone();
                        }
                    });
                });
            });
        if !open {
            self.show_profiles = false;
        }
        if let Some(name) = load_name {
            match self.load_profile_cmd(ctx, &name) {
                Ok(()) => self.profile_error.clear(),
                Err(e) => {
                    self.profile_error = e.clone();
                    action = Some(Err(e));
                }
            }
        }
        if let Some(r) = action {
            self.report(r);
        }
    }

    fn save_settings(&mut self) -> Result<(), String> {
        let path = model::config_dir().join("settings.json");
        let before = Settings::from_json(&model::read_json(&path));
        model::write_json(&path, &self.settings.to_json()).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
        self.keys = self.settings.keys.clone();
        if self.status.running && model::needs_restart(&before, &self.settings) {
            self.stop()?;
            self.start()?;
        }
        Ok(())
    }

    fn title_of(&self, id: &str) -> String {
        self.items.iter().find(|i| i.id == id).map(|i| i.title.clone()).unwrap_or_else(|| id.to_string())
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let label = if self.status.running { "Stop wallpaper" } else { "Start wallpaper" };
                let r = ui.button(label);
                self.areas[START] = Some((r.id, r.rect));
                if r.clicked() {
                    let r = self.toggle(ctx);
                    self.report(r);
                }
                ui.separator();
                let l = ui.label("Search");
                let r = ui.add(egui::TextEdit::singleline(&mut self.filter.search).desired_width(220.0)).labelled_by(l.id);
                self.areas[SEARCH] = Some((r.id, r.rect));
                let mut filters: Option<(egui::Id, egui::Rect)> = None;
                for f in FILTERS {
                    let r = ui.selectable_value(&mut self.filter.kind, f, f);
                    let entry = match filters { Some((id, _)) if self.filter.kind != f => id, _ => r.id };
                    filters = Some((entry, filters.map_or(r.rect, |a| a.1.union(r.rect))));
                }
                self.areas[FILTER] = filters;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let r = ui.selectable_label(self.show_playlists, "Playlists");
                    self.areas[PLAYLISTS] = Some((r.id, r.rect));
                    if r.clicked() {
                        self.show_playlists = !self.show_playlists;
                        self.playlist_names = model::playlist_names(&self.playlists_dir);
                    }
                    let r = ui.selectable_label(self.show_profiles, "Profiles");
                    if r.clicked() {
                        self.toggle_profiles(!self.show_profiles);
                    }
                    let r = ui.selectable_label(self.show_settings, "Settings");
                    self.areas[SETTINGS] = Some((r.id, r.rect));
                    if r.clicked() {
                        self.toggle_settings(ctx, !self.show_settings);
                    }
                    let r = ui.button("Refresh");
                    self.areas[REFRESH] = Some((r.id, r.rect));
                    if r.clicked() {
                        self.reload(ctx);
                    }
                });
            });
            let total = self.items.len();
            let filtered = self.filter.is_filtered();
            let shown_count = if filtered { filter::apply(&self.items, &self.metas, &self.filter).len() } else { total };
            let tags = filter::available_tags(&self.items, &self.metas);
            let unrated = filter::has_unrated(&self.items, &self.metas);
            let resolutions = filter::available_resolutions(&self.items, &self.metas);
            let sources = filter::available_sources(&self.items, &self.metas);
            let row2 = ui.horizontal_wrapped(|ui| {
                let l = ui.label("Age rating");
                egui::ComboBox::from_id_salt("filter_rating")
                    .selected_text(self.filter.rating.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.filter.rating, filter::RatingFilter::All, "All");
                        for r in filter::Rating::ALL {
                            ui.selectable_value(&mut self.filter.rating, filter::RatingFilter::Rated(r), r.label());
                        }
                        if unrated {
                            ui.selectable_value(&mut self.filter.rating, filter::RatingFilter::Unrated, "Unrated");
                        }
                    })
                    .response
                    .labelled_by(l.id);

                let l = ui.label("Genre");
                let cur_tag = self.filter.tag.as_deref().unwrap_or("All");
                egui::ComboBox::from_id_salt("filter_tag")
                    .selected_text(cur_tag)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.filter.tag, None, "All");
                        for t in &tags {
                            ui.selectable_value(&mut self.filter.tag, Some(t.clone()), t.as_str());
                        }
                    })
                    .response
                    .labelled_by(l.id);

                let l = ui.label("Resolution");
                let cur_res = self.filter.resolution.as_deref().unwrap_or("All");
                egui::ComboBox::from_id_salt("filter_resolution")
                    .selected_text(cur_res)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.filter.resolution, None, "All");
                        for res in &resolutions {
                            ui.selectable_value(&mut self.filter.resolution, Some((*res).to_string()), *res);
                        }
                    })
                    .response
                    .labelled_by(l.id);

                if sources.len() > 1 || self.filter.source.is_some() {
                    let l = ui.label("Source");
                    let cur_src = self.filter.source.map_or("All", filter::Source::label);
                    egui::ComboBox::from_id_salt("filter_source")
                        .selected_text(cur_src)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.filter.source, None, "All");
                            for s in &sources {
                                ui.selectable_value(&mut self.filter.source, Some(*s), s.label());
                            }
                        })
                        .response
                        .labelled_by(l.id);
                }

                let l = ui.label("Sort");
                egui::ComboBox::from_id_salt("sort_by")
                    .selected_text(self.filter.sort.label())
                    .show_ui(ui, |ui| {
                        for s in filter::SortBy::ALL {
                            ui.selectable_value(&mut self.filter.sort, s, s.label());
                        }
                    })
                    .response
                    .labelled_by(l.id);

                let dir_label = if self.filter.descending { "Desc" } else { "Asc" };
                if ui.button(dir_label).on_hover_text("Toggle ascending / descending order").clicked() {
                    self.filter.descending = !self.filter.descending;
                }

                if filtered {
                    ui.label(egui::RichText::new(format!("({shown_count} of {total})")).small().weak());
                }
                if ui.add_enabled(filtered, egui::Button::new("Reset")).clicked() {
                    self.filter.reset_filters();
                }
            });
            self.filter_extra_rect = Some(row2.response.rect);
        });
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let s = &self.status;
                let text = match (&s.running, &s.playing) {
                    (false, _) => "Stopped".to_string(),
                    (true, None) => format!("Running, nothing playing  ·  {} MB  ·  {} layer", s.rss_kb / 1024, s.layer),
                    (true, Some(id)) => {
                        let from = s.screens.iter().find(|x| x.playing.as_deref() == Some(id)).and_then(|x| x.playlist.as_ref()).map_or(String::new(), |p| format!(" from playlist {p}"));
                        format!("Playing {}{from}  ·  {} MB  ·  {} layer", self.title_of(id), s.rss_kb / 1024, s.layer)
                    }
                };
                ui.label(text);
                if self.pending.is_some() {
                    ui.separator();
                    ui.spinner();
                    ui.label("Loading…");
                }
                if !self.message.is_empty() {
                    ui.separator();
                    ui.colored_label(ui.visuals().warn_fg_color, &self.message);
                }
            });
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        match self.audio_sources_rx.as_ref().map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => {}
            Some(Ok(sources)) => {
                self.audio_sources_rx = None;
                self.audio_sources = sources;
                self.audio_sources_loaded = true;
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.audio_sources_rx = None;
                self.audio_sources_loaded = true;
            }
        }
        let picked = match self.pick.as_ref().map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => None,
            Some(r) => {
                self.pick = None;
                r.ok().flatten()
            }
        };
        if let Some(dir) = picked {
            if model::is_wallpaper_engine_dir(&dir) {
                self.settings.wallpaper_engine = dir.display().to_string();
                self.message.clear();
            } else {
                self.message = format!("{} is not the Wallpaper Engine folder: it has no assets folder. Pick the folder Steam opens with Browse local files, for example {WE_EXAMPLE}", dir.display());
            }
        }
        match self.sinks_rx.as_ref().map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => {}
            Some(Ok(list)) => {
                self.sinks = list;
                self.sinks_loaded = true;
                self.sinks_rx = None;
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.sinks_loaded = true;
                self.sinks_rx = None;
            }
        }
        let mut open = true;
        let mut save = false;
        let mut autostart = model::config_dir().with_file_name("autostart").join("rust-lwpe.desktop").exists();
        let mut autostart_changed = false;
        let mut first = None;
        let win = egui::Window::new("Settings").open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::RIGHT_TOP, [-8.0, 32.0]).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let r = ui.checkbox(&mut autostart, "Start at login");
                first = Some(r.id);
                autostart_changed = r.changed();
                info_tip(ui, "Writes an autostart desktop entry (~/.config/autostart/rust-lwpe.desktop) so the wallpaper daemon starts when you log in.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.show_tray_icon, "Show tray icon");
                info_tip(ui, "Shows an icon with a menu in the system tray while the wallpaper runs. Needs a bar or desktop that supports StatusNotifierItem icons. Saving a change restarts the wallpaper if it is running.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.override_wallpaper, "Override desktop wallpaper");
                info_tip(ui, "Draws above the desktop's own wallpaper (Omarchy, swaybg, hyprpaper), which can otherwise cover it after login.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.fix_for_kde, "Fix for KDE");
                info_tip(ui, "Draws on the bottom layer so Plasma's desktop does not hide the wallpaper. Covers desktop icons.");
            });
            ui.horizontal(|ui| {
                let r = ui.add(egui::Slider::new(&mut self.settings.fps, 1.0..=144.0).step_by(1.0).text("FPS"));
                self.sliders.insert(r.id);
                info_tip(ui, "Maximum frames drawn per second. Higher values look smoother and use more GPU and battery.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Only this screen");
                ui.add(egui::TextEdit::singleline(&mut self.settings.output).hint_text("all screens")).labelled_by(l.id);
                info_tip(ui, "Limits rust-lwpe to one output name (for example DP-1 or eDP-1). Leave empty to draw on all screens.");
            });
            self.displays_ui(ui, ctx);
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.discrete_gpu, "Use discrete GPU");
                info_tip(ui, "Uses the dedicated GPU instead of the integrated GPU. Uses more power and keeps the discrete GPU awake.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.pause_vram, "Pause when VRAM is exhausted");
                info_tip(ui, "Checks GPU video memory every 2 seconds. When usage reaches 95% or under 256 MiB remains, unloads the wallpapers with their GPU memory, offscreen pictures, web helpers and sound, and sends one desktop notification if notify-send is installed. Loads them again at 85% or less with at least 512 MiB free and room for them, waiting longer after each reload that runs out again. Uses VK_EXT_memory_budget, or Linux DRM sysfs when unavailable.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Post-processing");
                let cur = &mut self.settings.post_processing;
                ui.add_enabled_ui(cur != "displayhdr", |ui| {
                    egui::ComboBox::from_id_salt("post_processing")
                        .selected_text(if cur == "displayhdr" { "Ultra" } else { model::POST_PROCESSING.iter().find(|p| p.0 == cur.as_str()).map_or("Enabled", |p| p.1) })
                        .show_ui(ui, |ui| {
                            for (v, n) in model::POST_PROCESSING.iter().filter(|p| p.0 != "displayhdr") {
                                ui.selectable_value(cur, (*v).to_string(), *n);
                            }
                        })
                        .response
                        .labelled_by(l.id);
                });
                info_tip(ui, "Ultra adds a glow around bright lights (HDR bloom) in wallpapers made for it, and uses more memory and GPU. Disabled turns all bloom off.");
            });
            ui.horizontal(|ui| {
                let mut enabled = self.settings.post_processing == "displayhdr";
                if ui.checkbox(&mut enabled, "Display HDR").changed() {
                    model::set_display_hdr(&mut self.settings.post_processing, enabled);
                }
                if let Some(hint) = model::display_hdr_status_hint(&self.settings.post_processing, &self.status) {
                    ui.label(egui::RichText::new(hint).small().weak());
                }
                info_tip(ui, "Outputs HDR10 (PQ) when your monitor and compositor support Wayland color management; falls back to Ultra SDR otherwise");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Texture resolution");
                let cur = &mut self.settings.resolution;
                egui::ComboBox::from_id_salt("resolution")
                    .selected_text(model::TEXTURE_RESOLUTION.iter().find(|r| r.0 == cur.as_str()).map_or("High Quality", |r| r.1))
                    .show_ui(ui, |ui| {
                        for (v, n) in model::TEXTURE_RESOLUTION {
                            ui.selectable_value(cur, v.to_string(), n);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "High Performance skips the largest mip level on eligible scene textures to use less memory. Automatic does so when the scene is much larger than the screen.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Anti-aliasing");
                let cur = &mut self.settings.msaa;
                egui::ComboBox::from_id_salt("msaa")
                    .selected_text(model::MSAA.iter().find(|m| m.0 == cur.as_str()).map_or("None", |m| m.1))
                    .show_ui(ui, |ui| {
                        for (v, n) in model::MSAA {
                            ui.selectable_value(cur, v.to_string(), n);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "Smooths jagged edges on scene wallpapers using 2x, 4x, or 8x multisampling (clamped to what your GPU supports). Uses extra GPU memory when enabled; None uses zero extra memory.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Shadows");
                let cur = &mut self.settings.shadows;
                egui::ComboBox::from_id_salt("shadows")
                    .selected_text(model::SHADOW_QUALITY.iter().find(|s| s.0 == cur.as_str()).map_or("Medium", |s| s.1))
                    .show_ui(ui, |ui| {
                        for (v, n) in model::SHADOW_QUALITY {
                            ui.selectable_value(cur, v.to_string(), n);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "Shadow map detail for lit 3D scenes: Disabled turns shadows off with zero shadow-map memory; Low and Medium use 256 px tiles; High uses 512 px; Ultra uses 1024 px.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.pcss, "Soft shadows (PCSS)");
                if !matches!(self.settings.shadows.as_str(), "high" | "ultra") {
                    ui.weak("(High or Ultra shadows only)");
                }
                info_tip(ui, "Percentage-closer soft shadows that blur shadow edges by distance from the caster. Active only when Shadows is set to High or Ultra.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Ambient occlusion (SSAO)");
                let cur = &mut self.settings.ssao;
                egui::ComboBox::from_id_salt("ssao")
                    .selected_text(model::SSAO_QUALITY.iter().find(|s| s.0 == cur.as_str()).map_or("Disabled", |s| s.1))
                    .show_ui(ui, |ui| {
                        for (v, n) in model::SSAO_QUALITY {
                            ui.selectable_value(cur, v.to_string(), n);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, model::SSAO_WARN_TOOLTIP);
            });
            ui.horizontal(|ui| {
                let l = ui.label("Volumetric lighting");
                let cur = &mut self.settings.volumetrics;
                egui::ComboBox::from_id_salt("volumetrics")
                    .selected_text(model::VOLUMETRICS_QUALITY.iter().find(|s| s.0 == cur.as_str()).map_or("Medium", |s| s.1))
                    .show_ui(ui, |ui| {
                        for (v, n) in model::VOLUMETRICS_QUALITY {
                            ui.selectable_value(cur, v.to_string(), n);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "The glow of lights in the air, in scenes whose lights have it. Lower levels use less GPU time and memory.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.reflection, "Reflections");
                info_tip(ui, "Draws screen-space and mirror reflections on scene materials that enable them. Turning this off skips reflection targets and uses no extra GPU memory.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Process priority");
                let cur = &mut self.settings.process_priority;
                egui::ComboBox::from_id_salt("process_priority")
                    .selected_text(model::PROCESS_PRIORITY.iter().find(|p| p.0 == cur.as_str()).map_or("Normal", |p| p.1))
                    .show_ui(ui, |ui| {
                        for (v, n) in model::PROCESS_PRIORITY {
                            ui.selectable_value(cur, v.to_string(), n);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "Below normal lowers the daemon and helper priority (nice 10) so wallpapers yield CPU time to other apps.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.settings.muted, "Mute all wallpapers");
                info_tip(ui, "Each wallpaper has its own Volume in its options.");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Media blocklist");
                let r = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.media_blocklist_text)
                            .hint_text("e.g. spotify, chromium, vlc")
                            .desired_width(220.0),
                    )
                    .labelled_by(l.id);
                if r.changed() {
                    self.settings.media_blocklist = model::parse_media_blocklist_text(&self.media_blocklist_text);
                }
                info_tip(ui, "Comma-separated MPRIS players to ignore for now-playing (bus name without org.mpris.MediaPlayer2. or .instance suffix, Identity, or DesktopEntry).");
            });
            ui.horizontal(|ui| {
                let l = ui.label("Audio output device");
                let saved = self.settings.audio_output_device.clone();
                let selected = match saved.as_deref() {
                    None => "Default".to_string(),
                    Some(name) if self.sinks_loaded && !self.sinks.iter().any(|s| s == name) => format!("{name} (unavailable)"),
                    Some(name) => name.to_string(),
                };
                egui::ComboBox::from_id_salt("audio_output_device")
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.settings.audio_output_device, None, "Default");
                        for sink in &self.sinks {
                            ui.selectable_value(&mut self.settings.audio_output_device, Some(sink.clone()), sink.as_str());
                        }
                        if let Some(name) = saved.as_deref()
                            && !self.sinks.iter().any(|s| s == name)
                        {
                            let label = if self.sinks_loaded { format!("{name} (unavailable)") } else { name.to_string() };
                            ui.selectable_value(&mut self.settings.audio_output_device, Some(name.to_string()), label);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "Routes scene, video and custom sound to this PulseAudio/PipeWire sink. Web wallpapers pass both PULSE_SINK and PIPEWIRE_NODE (covering pulsesink and native pipewiresink).");
            });
            self.audio_recording_ui(ui);
            ui.horizontal(|ui| {
                ui.label("Playback");
                info_tip(ui, "Choose what wallpapers do while another app uses the screen, speakers, or battery. When several match, the strongest wins: Keep running < Mute < Pause < Stop.");
            });
            let names = [("play", "Keep running"), ("mute", "Mute"), ("pause", "Pause"), ("stop", "Stop (free memory)")];
            let rule_tips = [
                "Action when another app window is focused.",
                "Action when the focused app window is maximized.",
                "Action when the focused app window is fullscreen.",
                "Action when another app is actively playing audible sound (checked every 2 s).",
                "Action when the laptop charger is unplugged (checked every 5 s).",
                "Action when a display goes to sleep (DPMS off). Always applies per screen.",
            ];
            egui::Grid::new("playback").num_columns(3).show(ui, |ui| {
                if self.status.screens.len() > 1 {
                    let l = ui.label("Apply to");
                    let cur = &mut self.settings.playback_screens;
                    egui::ComboBox::from_id_salt("playback_screens")
                        .selected_text(if cur == "all" { "All screens" } else { "Each screen" })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(cur, "each".to_string(), "Each screen");
                            ui.selectable_value(cur, "all".to_string(), "All screens");
                        })
                        .response
                        .labelled_by(l.id);
                    info_tip(ui, "Each screen reacts only to windows on that monitor. All screens reacts to windows on any monitor.");
                    ui.end_row();
                }
                for (i, what) in ["Other app focused", "Other app maximized", "Other app fullscreen", "Other app playing audio", "Laptop on battery", "Display asleep"].into_iter().enumerate() {
                    let l = ui.label(what);
                    let cur = &mut self.settings.playback[i];
                    egui::ComboBox::from_id_salt(model::PLAYBACK_KEYS[i])
                        .selected_text(names.iter().find(|n| n.0 == cur.as_str()).map_or("Keep running", |n| n.1))
                        .show_ui(ui, |ui| {
                            for (v, n) in names {
                                ui.selectable_value(cur, v.to_string(), n);
                            }
                        })
                        .response
                        .labelled_by(l.id);
                    info_tip(ui, rule_tips[i]);
                    ui.end_row();
                }
            });
            self.application_rules_ui(ui);
            ui.horizontal(|ui| {
                ui.label("Wallpaper Engine folder");
                if ui.add_enabled(self.pick.is_none(), egui::Button::new("Browse…")).clicked() {
                    self.pick = Some(spawn_pick(ctx.clone(), "Wallpaper Engine folder".into(), None));
                }
                if ui.add_enabled(!self.settings.wallpaper_engine.is_empty(), egui::Button::new("Clear")).clicked() {
                    self.settings.wallpaper_engine.clear();
                }
                info_tip(ui, "Pick steamapps/common/wallpaper_engine if Steam is on another drive. Clear returns to automatic detection.");
            });
            let we = if self.settings.wallpaper_engine.is_empty() { "Found automatically" } else { self.settings.wallpaper_engine.as_str() };
            ui.label(egui::RichText::new(we).small().weak());
            self.hotkeys_ui(ui);
            self.controls_ui(ui);
            ui.horizontal(|ui| {
                save = ui.add_enabled(self.pending.is_none(), egui::Button::new("Save")).clicked();
                info_tip(ui, "Saving restarts the wallpaper if it is running, unless only keys changed.");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).small().weak());
                });
            });
        });
        if let (Some(w), Some(id), Some((_, button))) = (win, first, self.areas[SETTINGS]) {
            self.areas[SETTINGS] = Some((id, button));
            self.windows.push((SETTINGS, w.response.layer_id));
        }
        if autostart_changed {
            let r = self.cli(&["autostart", if autostart { "on" } else { "off" }]).map(drop);
            self.report(r);
        }
        if save && self.pending.is_none() {
            self.capturing_hotkey = None;
            self.moving_split = None;
            self.audio_sources_rx = None;
            match self.save_settings() {
                Ok(()) => self.reload(ctx),
                Err(e) => self.message = e,
            }
            self.sinks_rx = None;
        } else if !open {
            self.toggle_settings(ctx, false);
        }
        self.show_settings = self.show_settings && open && !save;
    }

    /// Opens or closes Settings; either way the window shows the saved settings.
    fn toggle_settings(&mut self, ctx: &egui::Context, show: bool) {
        self.show_settings = show;
        self.capturing = None;
        self.capturing_hotkey = None;
        self.moving_split = None;
        self.settings = Settings::from_json(&model::read_json(&model::config_dir().join("settings.json")));
        self.media_blocklist_text = self.settings.media_blocklist.join(", ");
        if show {
            self.playlist_names = model::playlist_names(&self.playlists_dir);
            self.profile_entries = profiles::list_profiles(&self.profiles_dir);
        }
        self.sinks.clear();
        self.sinks_loaded = false;
        self.sinks_rx = show.then(|| spawn_sinks(ctx.clone()));
        self.audio_sources.clear();
        self.audio_sources_loaded = false;
        self.audio_sources_rx = show.then(|| spawn_audio_sources(ctx.clone()));
    }

    /// Settings > Application rules: per-app overrides (app id substring, condition, action).
    fn application_rules_ui(&mut self, ui: &mut egui::Ui) {
        let count = self.settings.application_rules.len();
        let header = if count == 0 { "Application rules".to_string() } else { format!("Application rules ({count})") };
        egui::CollapsingHeader::new(header).id_salt("application_rules").show(ui, |ui| {
            let mut remove = None;
            let conditions = model::APP_CONDITIONS;
            let actions = model::APP_ACTIONS;
            if count == 0 {
                ui.label(egui::RichText::new("No application rules.").small().weak());
            } else {
                egui::ScrollArea::vertical().id_salt("app_rules_scroll").max_height(180.0).show(ui, |ui| {
                    egui::Grid::new("application_rules_grid").num_columns(5).show(ui, |ui| {
                        for (i, rule) in self.settings.application_rules.iter_mut().enumerate() {
                            // A grid cell offers a text field only the 40 px it starts with, whatever its desired width.
                            let r = ui.add_sized(
                                [140.0, ui.spacing().interact_size.y],
                                egui::TextEdit::singleline(&mut rule.app)
                                    .id_salt(("app_rule_app", i))
                                    .hint_text("app id")
                                    .char_limit(model::MAX_APPLICATION_RULE_APP_LEN),
                            );
                            if r.changed() && rule.app.len() > model::MAX_APPLICATION_RULE_APP_LEN {
                                let mut end = model::MAX_APPLICATION_RULE_APP_LEN;
                                while !rule.app.is_char_boundary(end) {
                                    end -= 1;
                                }
                                rule.app.truncate(end);
                            }
                            egui::ComboBox::from_id_salt(("app_rule_cond", i))
                                .selected_text(conditions.iter().find(|c| c.0 == rule.condition.as_str()).map_or("Is running", |c| c.1))
                                .width(100.0)
                                .show_ui(ui, |ui| {
                                    for (v, n) in conditions {
                                        ui.selectable_value(&mut rule.condition, v.to_string(), n);
                                    }
                                });
                            egui::ComboBox::from_id_salt(("app_rule_action", i))
                                .selected_text(actions.iter().find(|a| a.0 == rule.action.as_str()).map_or("Keep running", |a| a.1))
                                .width(120.0)
                                .show_ui(ui, |ui| {
                                    for (v, n) in actions {
                                        if ui.selectable_value(&mut rule.action, v.to_string(), n).changed() {
                                            rule.file.clear();
                                        }
                                    }
                                });
                            if rule.loads() {
                                egui::ComboBox::from_id_salt(("app_rule_file", i))
                                    .selected_text(rule_target_label(rule, &self.items))
                                    .width(150.0)
                                    .truncate()
                                    .show_ui(ui, |ui| {
                                        for (file, label) in rule_targets(rule, &self.items, &self.playlist_names, &self.profile_entries) {
                                            ui.selectable_value(&mut rule.file, file, label);
                                        }
                                    });
                            } else {
                                ui.label("");
                            }
                            if ui.small_button("Remove").clicked() {
                                remove = Some(i);
                            }
                            ui.end_row();
                        }
                    });
                });
            }
            if let Some(i) = remove {
                self.settings.application_rules.remove(i);
            }
            ui.horizontal(|ui| {
                let can_add = self.settings.application_rules.len() < model::MAX_APPLICATION_RULES;
                if ui.add_enabled(can_add, egui::Button::new("Add rule")).clicked() {
                    self.settings.application_rules.push(model::ApplicationRule::default());
                }
                info_tip(ui, "Matches window app_id (or PulseAudio/PipeWire stream name, binary, or app id for audio rules) as a case-insensitive substring (max 64 rules). Maximized, fullscreen, and audio match even when unfocused; play does not override the global audio rule. Load wallpaper, playlist, and profile last while the rule matches, then your own choice returns; the first matching load rule wins, a profile covers every screen, and a paused or stopped screen changes when it plays again. Rules without an app or a target are not saved.");
            });
        });
    }

    /// Settings > Audio recording: source device, volume (0..=200, 50 = 1.0x), and threshold (0..=10).
    fn audio_recording_ui(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Audio recording").show(ui, |ui| {
            let selected_text = if self.settings.audio_input_device == model::AUDIO_INPUT_DEFAULT_DEVICE {
                "Default".to_string()
            } else {
                self.settings.audio_input_device.clone()
            };
            let cur = &mut self.settings.audio_input_device;
            egui::Grid::new("audio_recording").num_columns(3).show(ui, |ui| {
                let l = ui.label("Recording device");
                egui::ComboBox::from_id_salt("audioinputdevice")
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(cur, model::AUDIO_INPUT_DEFAULT_DEVICE.to_string(), "Default");
                        if cur.as_str() != model::AUDIO_INPUT_DEFAULT_DEVICE
                            && !self.audio_sources.iter().any(|s| s == cur.as_str())
                        {
                            let saved = cur.clone();
                            ui.selectable_value(cur, saved.clone(), saved.as_str());
                        }
                        for src in &self.audio_sources {
                            ui.selectable_value(cur, src.clone(), src.as_str());
                        }
                    })
                    .response
                    .labelled_by(l.id);
                info_tip(ui, "Applies to scenes that react to system audio.");
                ui.end_row();

                let l = ui.label("Recording volume");
                let r = ui
                    .add(egui::Slider::new(&mut self.settings.audio_input_volume, 0.0..=model::AUDIO_INPUT_MAX_VOLUME).step_by(1.0))
                    .labelled_by(l.id);
                self.sliders.insert(r.id);
                info_tip(ui, "Volume 50 is 1.0x gain (0 to 200).");
                ui.end_row();

                let l = ui.label("Recording threshold");
                let r = ui
                    .add(
                        egui::Slider::new(&mut self.settings.audio_input_threshold, 0.0..=model::AUDIO_INPUT_MAX_THRESHOLD)
                            .step_by(0.1)
                            .fixed_decimals(2),
                    )
                    .labelled_by(l.id);
                self.sliders.insert(r.id);
                info_tip(ui, "Zeroes audio peaks below the cutoff (0 disables it).");
                ui.end_row();
            });
            if self.audio_sources_rx.is_some() {
                ui.label(egui::RichText::new("Loading devices…").small().weak());
            } else if self.audio_sources_loaded && self.audio_sources.is_empty() {
                ui.label(egui::RichText::new("No devices found").small().weak());
            }
        });
    }

    /// Settings > Global hotkeys: keys that work in any app, for Wallpaper Engine's actions and for
    /// wallpapers, playlists and profiles of the user's choice.
    fn hotkeys_ui(&mut self, ui: &mut egui::Ui) {
        let count = model::normalize_hotkeys(&self.settings.hotkeys).len();
        let header = if count == 0 { "Global hotkeys".to_string() } else { format!("Global hotkeys ({count})") };
        egui::CollapsingHeader::new(header).id_salt("global_hotkeys").show(ui, |ui| {
            let problems: Vec<Option<&str>> = (0..self.settings.hotkeys.len()).map(|i| model::hotkey_problem(&self.settings.hotkeys, i)).collect();
            let (mut asked, mut remove) = (None, None);
            egui::ScrollArea::vertical().id_salt("global_hotkeys_scroll").max_height(260.0).show(ui, |ui| {
                egui::Grid::new("global_hotkeys_grid").num_columns(2).show(ui, |ui| {
                    for (id, name) in model::HOTKEY_ACTIONS {
                        let label = ui.label(name).id;
                        // An action gets an entry once it has keys or waits for them.
                        let at = self.settings.hotkeys.iter().position(|h| h.id == id);
                        let i = at.unwrap_or(self.settings.hotkeys.len());
                        let mut hotkey = at.map_or_else(|| model::Hotkey { id: id.into(), ..Default::default() }, |i| self.settings.hotkeys[i].clone());
                        let waiting = self.capturing_hotkey == Some(i);
                        let pressed = hotkey_keys(ui, id, label, &mut hotkey.trigger, waiting, problems.get(i).copied().flatten());
                        if pressed {
                            asked = Some(i);
                        }
                        if at.is_some() {
                            self.settings.hotkeys[i] = hotkey;
                        } else if pressed || !hotkey.trigger.is_empty() {
                            self.settings.hotkeys.push(hotkey);
                        }
                        ui.end_row();
                    }
                    for (i, hotkey) in self.settings.hotkeys.iter_mut().enumerate() {
                        let Some((kind, target)) = hotkey.id.split_once(':').map(|(k, t)| (k.to_string(), t.to_string())) else { continue };
                        // The same lists that a load rule chooses from.
                        let rule = |kind: &str, file: &str| model::ApplicationRule { action: format!("load{kind}"), file: file.into(), ..Default::default() };
                        let label = ui
                            .horizontal(|ui| {
                                let name = model::HOTKEY_TARGETS.iter().find(|t| t.0 == kind).map_or("", |t| t.1);
                                let list = egui::ComboBox::from_id_salt(("hotkey_kind", i)).selected_text(name).width(130.0).show_ui(ui, |ui| {
                                    for (v, n) in model::HOTKEY_TARGETS {
                                        if ui.selectable_label(kind == v, n).clicked() && kind != v {
                                            hotkey.id = format!("{v}:");
                                        }
                                    }
                                });
                                let current = rule(&kind, &target);
                                egui::ComboBox::from_id_salt(("hotkey_target", i)).selected_text(rule_target_label(&current, &self.items)).width(150.0).truncate().show_ui(ui, |ui| {
                                    for (file, name) in rule_targets(&current, &self.items, &self.playlist_names, &self.profile_entries) {
                                        if ui.selectable_label(file == target, name).clicked() {
                                            hotkey.id = format!("{kind}:{file}");
                                        }
                                    }
                                });
                                list.response.id
                            })
                            .inner;
                        ui.horizontal(|ui| {
                            let waiting = self.capturing_hotkey == Some(i);
                            if hotkey_keys(ui, &format!("custom {i}"), label, &mut hotkey.trigger, waiting, problems.get(i).copied().flatten()) {
                                asked = Some(i);
                            }
                            if ui.small_button("Remove").clicked() {
                                remove = Some(i);
                            }
                        });
                        ui.end_row();
                    }
                });
            });
            if let Some(i) = asked {
                self.capturing_hotkey = if self.capturing_hotkey == Some(i) { None } else { Some(i) };
                self.capturing = None;
            }
            if let Some(i) = remove {
                self.settings.hotkeys.remove(i);
                self.capturing_hotkey = None;
            }
            ui.horizontal(|ui| {
                let custom = self.settings.hotkeys.iter().filter(|h| h.id.contains(':')).count();
                if ui.add_enabled(custom + model::HOTKEY_ACTIONS.len() < model::MAX_HOTKEYS, egui::Button::new("Add hotkey")).clicked() {
                    self.settings.hotkeys.push(model::Hotkey { id: format!("{}:", model::HOTKEY_TARGETS[0].0), ..Default::default() });
                }
                info_tip(ui, "Keys that work while any app is focused, through the desktop's GlobalShortcuts portal (XDG). Use Ctrl, Shift, Alt or Super with a key; type combinations with Super, which this window cannot see pressed. Your desktop may ask before it allows them, and decides the final keys: change them later in its own shortcut settings. Hyprland ignores the keys set here: bind each hotkey there, for example to the global shortcut rust-lwpe:pause. Saving a change restarts the wallpaper if it is running. Rows without keys or a target are not saved.");
            });
        });
    }

    /// Settings > Controls: each action's keys, a button to add one, and a reset.
    fn controls_ui(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Controls").show(ui, |ui| {
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                egui::Grid::new("controls").num_columns(2).show(ui, |ui| {
                    for a in Action::ALL {
                        ui.label(a.label());
                        ui.horizontal_wrapped(|ui| {
                            for s in self.settings.keys.keys(a).to_vec() {
                                if ui.small_button(format!("{}  ×", s.text())).on_hover_text("Remove this key").clicked() {
                                    self.settings.keys.unbind(a, s);
                                }
                            }
                            let waiting = self.capturing == Some(a);
                            if ui.selectable_label(waiting, if waiting { "Press a key…" } else { "Add key" }).clicked() {
                                self.capturing = if waiting { None } else { Some(a) };
                                self.capturing_hotkey = None;
                            }
                        });
                        ui.end_row();
                    }
                });
            });
            ui.horizontal(|ui| {
                if ui.button("Reset keys to defaults").clicked() {
                    self.settings.keys = keys::Keymap::default();
                }
                info_tip(ui, "Keys work while this window is focused. A key given to a new action leaves its old one.");
            });
        });
    }

    /// One row per connected screen: mode selector plus per-display actions (mute, copy, swap, flip clone).
    fn displays_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.status.screens.is_empty() {
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Displays");
            info_tip(ui, "Saved per monitor. A new monitor duplicates the first screen.");
        });
        let modes = [("own", "Own wallpaper"), ("duplicate", "Duplicate"), ("extend", "Extend")];
        let screens = self.status.screens.clone();
        let mut cmds: Vec<Vec<String>> = Vec::new();
        let multi = screens.len() >= 2;
        let can_cmd = self.status.running && self.pending.is_none();
        let own_count = screens.iter().filter(|s| s.anchor == s.name).count();
        let mut physical: Vec<&model::ScreenStatus> = Vec::new();
        for s in &screens {
            if !physical.iter().any(|p| model::physical_key(p) == model::physical_key(s)) {
                physical.push(s);
            }
        }
        for s in physical {
            self.split_ui(ui, s, &mut cmds);
        }
        let split_pending = !cmds.is_empty() || self.pending.is_some();
        egui::Grid::new("displays").num_columns(3).show(ui, |ui| {
            for s in &screens {
                let (mut mode, mut of) = model::display_mode(&self.settings.displays, s);
                let l = ui.label(&s.name).on_hover_text(&s.key);
                let before = (mode.clone(), of.clone());
                if multi {
                    let mut edited = false;
                    ui.add_enabled_ui(!split_pending, |ui| {
                        egui::ComboBox::from_id_salt(("mode", &s.key))
                            .selected_text(modes.iter().find(|m| m.0 == mode).map_or("Own wallpaper", |m| m.1))
                            .show_ui(ui, |ui| {
                                for (v, n) in modes {
                                    if ui.selectable_value(&mut mode, v.to_string(), n).changed() {
                                        edited = true;
                                    }
                                }
                            })
                            .response
                            .labelled_by(l.id);
                    });
                    if mode == "own" {
                        ui.label("");
                    } else {
                        let others: Vec<&model::ScreenStatus> = screens.iter().filter(|o| o.key != s.key).collect();
                        if edited && !others.iter().any(|o| o.key == of) {
                            of = others.first().map(|o| o.key.clone()).unwrap_or_default();
                        }
                        let name = others
                            .iter()
                            .find(|o| o.key == of)
                            .map(|o| format!("of {}", o.name))
                            .unwrap_or_else(|| if of.is_empty() { String::new() } else { format!("of {of}") });
                        ui.add_enabled_ui(!split_pending, |ui| {
                            egui::ComboBox::from_id_salt(("of", &s.key))
                                .selected_text(name)
                                .show_ui(ui, |ui| {
                                    for o in &others {
                                        if ui.selectable_value(&mut of, o.key.clone(), format!("of {}", o.name)).changed() {
                                            edited = true;
                                        }
                                    }
                                })
                                .response
                                .labelled_by(l.id);
                        });
                    }
                    if edited && !split_pending && (mode.clone(), of.clone()) != before {
                        model::set_display(&mut self.settings.displays, &s.key, &mode, &of);
                    }
                } else {
                    ui.label("Own wallpaper");
                    ui.label("");
                }
                ui.end_row();

                ui.label("");
                ui.horizontal_wrapped(|ui| {
                    let is_anchor = s.anchor == s.name;
                    let muted = model::display_muted(&self.settings.displays, s);
                    let mute_label = if muted { "Unmute" } else { "Mute" };
                    let mute_btn = ui.add_enabled(can_cmd && is_anchor, egui::Button::new(mute_label));
                    if mute_btn.clicked() {
                        model::set_display_muted(&mut self.settings.displays, &s.key, &mode, &of, !muted);
                        cmds.push(mute_args(&s.name, !muted));
                    }
                    if !is_anchor {
                        info_tip(ui, &format!("Shares audio with {}. Mute {} or set this display to Own wallpaper.", s.anchor, s.anchor));
                    }

                    if multi {
                        let copy_targets: Vec<&model::ScreenStatus> = screens.iter().filter(|o| o.key != s.key && o.name != s.anchor).collect();
                        ui.add_enabled_ui(can_cmd && !copy_targets.is_empty(), |ui| {
                            ui.menu_button("Copy to", |ui| {
                                for dst in copy_targets {
                                    if ui.button(&dst.name).clicked() {
                                        model::set_display(&mut self.settings.displays, &dst.key, "own", "");
                                        cmds.push(copy_args(&s.name, &dst.name));
                                        ui.close_menu();
                                    }
                                }
                            });
                        });
                        ui.add_enabled_ui(can_cmd && is_anchor && own_count >= 2, |ui| {
                            ui.menu_button("Swap with", |ui| {
                                for other in screens.iter().filter(|o| o.key != s.key && o.anchor == o.name) {
                                    if ui.button(&other.name).clicked() {
                                        cmds.push(swap_args(&s.name, &other.name));
                                        ui.close_menu();
                                    }
                                }
                            });
                        });
                    }

                    let mut flipped = model::display_flip(&self.settings.displays, s);
                    let flip_check = model::can_flip_display(&mode);
                    let flip_ready = !self.status.running || self.pending.is_none();
                    let r = ui.add_enabled(flip_check.is_ok() && flip_ready, egui::Checkbox::new(&mut flipped, "Flip clone display"));
                    if r.changed()
                        && let Ok(()) = model::set_display_flip(&mut self.settings.displays, &s.key, &mode, &of, flipped)
                        && can_cmd
                        && s.mode == "duplicate"
                        && s.anchor != s.name
                    {
                        cmds.push(flip_args(&s.name, flipped));
                    }
                    if let Err(msg) = flip_check {
                        info_tip(ui, &format!("Flip Clone Display: {msg}"));
                    }
                });
                ui.label("");
                ui.end_row();
            }
        });
        if !cmds.is_empty() {
            self.cli_bg(ctx, cmds);
        }
    }

    /// How the monitor of `s` is split: grids to choose from, and each split line with its place.
    fn split_ui(&mut self, ui: &mut egui::Ui, s: &model::ScreenStatus, cmds: &mut Vec<Vec<String>>) {
        const PRESETS: [(u8, u8, &str); 7] = [(1, 1, "Off"), (2, 1, "2×1"), (3, 1, "3×1"), (4, 1, "4×1"), (1, 2, "1×2"), (2, 2, "2×2"), (3, 2, "3×2")];
        let (key, name) = (model::physical_key(s), model::physical_name(s));
        let split = model::display_split(&self.settings.displays, s);
        let ready = !self.status.running || self.pending.is_none();
        let mut edit: Option<(Target, Edit)> = None;
        ui.horizontal_wrapped(|ui| {
            let l = ui.label(format!("Split {name}:")).on_hover_text(key);
            ui.add_enabled_ui(ready, |ui| {
                let selected = match &split {
                    Split::Grid { cols: 1, rows: 1 } => "Off".into(),
                    Split::Grid { cols, rows } => format!("{cols}×{rows}"),
                    Split::Lines(_) => "Custom".into(),
                };
                let mut next = split.clone();
                egui::ComboBox::from_id_salt(("split", key))
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for (cols, rows, label) in PRESETS {
                            ui.selectable_value(&mut next, Split::Grid { cols, rows }, label);
                        }
                    })
                    .response
                    .labelled_by(l.id);
                if next != split {
                    edit = Some((Target::Monitor, Edit::Set(next)));
                }
                ui.menu_button("Add split line", |ui| {
                    for i in 0..split.regions() {
                        ui.horizontal(|ui| {
                            ui.label(if split.is_active() { format!("#{}", i + 1) } else { "Whole screen".into() });
                            for (direction, label) in [(Direction::Vertical, "Vertical"), (Direction::Horizontal, "Horizontal")] {
                                let add = (Target::Region(i), Edit::Add(direction, 0.5));
                                let refused = split.edit(&add.0, &add.1).err();
                                let button = ui.add_enabled(refused.is_none(), egui::Button::new(label));
                                if button.on_disabled_hover_text(refused.unwrap_or_default()).clicked() {
                                    edit = Some(add);
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                });
                if ui.add_enabled(split.is_active(), egui::Button::new("Remove all splits")).clicked() {
                    edit = Some((Target::Monitor, Edit::Set(Split::unsplit())));
                }
            });
            info_tip(ui, "Splits a monitor into regions (such as DP-1#1 and DP-1#2) that each play their own wallpaper: an equal grid, or lines anywhere. A vertical line divides the screen or a region into left and right, a horizontal one into top and bottom. A monitor can have up to 16 regions.");
        });
        if split.is_active() {
            ui.horizontal_top(|ui| {
                let mut shown = split.clone();
                let lines = model::split_lines(&split);
                if let Some((target, position)) = &self.moving_split
                    && let Some(l) = lines.iter().find(|l| split_target(name, &Target::Path(l.path.clone())) == *target)
                    && let Ok((moved, _)) = split.edit(&Target::Path(l.path.clone()), &Edit::Move(*position))
                {
                    shown = moved;
                }
                split_preview(ui, &shown, model::monitor_size(s).unwrap_or([16.0, 9.0]));
                ui.vertical(|ui| {
                    for line in &lines {
                        let at = Target::Path(line.path.clone());
                        let target = split_target(name, &at);
                        ui.add_enabled_ui(ready, |ui| {
                            ui.horizontal(|ui| {
                                ui.add_space(12.0 * line.path.len() as f32);
                                let what = match line.direction {
                                    Direction::Vertical => "Vertical",
                                    Direction::Horizontal => "Horizontal",
                                };
                                let l = ui.label(format!("{what}, {} | {}", line.sides[0], line.sides[1])).on_hover_text(&target);
                                let moving = self.moving_split.as_ref().filter(|m| m.0 == target).map(|m| m.1);
                                let mut percent = moving.unwrap_or(line.position) * 100.0;
                                let range = split::MIN_POSITION * 100.0..=split::MAX_POSITION * 100.0;
                                let field = egui::DragValue::new(&mut percent)
                                    .speed(0.25)
                                    .range(range)
                                    .custom_formatter(|v, _| split::percent(v / 100.0))
                                    .custom_parser(|t| t.trim().trim_end_matches('%').parse().ok().filter(|v: &f64| v.is_finite()))
                                    .update_while_editing(false);
                                let r = ui.add(field).labelled_by(l.id);
                                if r.changed() {
                                    self.moving_split = Some((target.clone(), (percent / 100.0).clamp(split::MIN_POSITION, split::MAX_POSITION)));
                                }
                                if !r.dragged()
                                    && let Some((_, position)) = self.moving_split.take_if(|m| m.0 == target)
                                {
                                    let position = ((position * 1000.0).round() / 1000.0).clamp(split::MIN_POSITION, split::MAX_POSITION);
                                    if (position - line.position).abs() > 1e-9 {
                                        edit = Some((at.clone(), Edit::Move(position)));
                                    }
                                }
                                if ui.small_button("Remove").on_hover_text("Joins the regions on both sides of this line, and removes the lines inside them").clicked() {
                                    edit = Some((at, Edit::Remove));
                                }
                            });
                        });
                    }
                });
            });
        }
        if let Some((target, edit)) = edit {
            match model::edit_display_split(&mut self.settings.displays, s, &self.status.screens, &target, &edit) {
                Ok(()) if self.status.running && self.pending.is_none() => cmds.push(split_args(&split_target(name, &target), &edit)),
                Ok(()) => {}
                Err(e) => self.message = e,
            }
        }
    }

    fn details(&mut self, ctx: &egui::Context) {
        let Some(item) = self.selected.as_ref().and_then(|id| self.items.iter().find(|i| &i.id == id)).cloned() else { return };
        if let Some((key, rx)) = self.prop_pick.take() {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => self.prop_pick = Some((key, rx)),
                r => {
                    if let Ok(Some(path)) = r {
                        self.values.insert(key, path.display().to_string().into());
                    }
                }
            }
        }
        let mut action: Option<Result<(), String>> = None;
        let mut pick = None;
        let (mut first, mut apply) = (None, None);
        let panel = egui::SidePanel::right("details").default_width(340.0).show(ctx, |ui| {
            // pinned so a long options list can't push Apply out of view
            if !self.props.is_empty() {
                egui::TopBottomPanel::bottom("details_actions").show_inside(ui, |ui| {
                    ui.horizontal(|ui| {
                        let r = ui.button("Apply");
                        apply = Some(r.id);
                        if r.clicked() {
                            action = Some(self.save_props(ctx, false));
                        }
                        if ui.button("Reset to defaults").clicked() {
                            action = Some(self.save_props(ctx, true));
                        }
                    });
                });
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                if let Some(t) = self.thumbs.get(&item.id) {
                    let w = ui.available_width();
                    let sz = t.size_vec2();
                    ui.add(egui::Image::new(t).fit_to_exact_size(egui::vec2(w, w * sz.y / sz.x.max(1.0))));
                }
                ui.heading(&item.title);
                ui.label(format!("{}  ·  {}", item.kind, item.id));
                if let Some(meta) = self.metas.get(&item.id) {
                    let mut parts: Vec<String> = Vec::new();
                    if let Some(r) = meta.rating {
                        parts.push(r.label().to_string());
                    }
                    if let Some(res) = meta.resolution {
                        parts.push(res.display_label());
                    }
                    if !meta.tags.is_empty() {
                        parts.push(meta.tags.join(", "));
                    }
                    if !parts.is_empty() {
                        ui.label(egui::RichText::new(parts.join("  ·  ")).small().weak());
                    }
                }
                let own: Vec<String> = self.status.own_screens().into_iter().map(str::to_string).collect();
                if own.len() > 1 {
                    ui.horizontal(|ui| {
                        let l = ui.label("Play on");
                        let r = egui::ComboBox::from_id_salt("play_on")
                            .selected_text(self.play_on.clone().filter(|n| own.contains(n)).unwrap_or_else(|| "First screen".into()))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.play_on, None, "First screen");
                                for n in &own {
                                    ui.selectable_value(&mut self.play_on, Some(n.clone()), n);
                                }
                            })
                            .response
                            .labelled_by(l.id);
                        first = Some(r.id);
                    });
                }
                let playing = self.playing_here(&item.id);
                let label = if playing { "Current wallpaper" } else { "Set as wallpaper" };
                let can_window = item.supported && can_play_in_window(&item.kind);
                ui.horizontal_wrapped(|ui| {
                    let r = ui.add_enabled(item.supported && !playing, egui::Button::new(label));
                    if item.supported && !playing {
                        first = first.or(Some(r.id));
                    }
                    if r.clicked() {
                        action = Some(self.play(ctx, &item.id));
                    }
                    let w = ui.add_enabled(can_window, egui::Button::new("Play in Window"));
                    if can_window {
                        first = first.or(Some(w.id));
                    }
                    if w.clicked() {
                        action = Some(self.play_in_window(&item.id, &item.kind));
                    }
                });
                if !item.supported {
                    ui.label("Not supported: missing file or helper.");
                }
                ui.separator();
                ui.heading("Presets");
                ui.horizontal(|ui| {
                    if ui.button("Load").clicked() {
                        let entries = presets::list_presets(&self.presets_dir, &item.id);
                        self.preset_modal = Some(PresetModal::Load {
                            show_all: false,
                            for_wallpaper: item.id.clone(),
                            entries,
                            selected: None,
                            error: String::new(),
                        });
                    }
                    if ui.button("Save").clicked() {
                        self.preset_modal = Some(PresetModal::Save {
                            name: String::new(),
                            error: String::new(),
                        });
                    }
                    if ui.button("Share JSON").clicked() {
                        let ov = presets::current_overrides_map(&self.props, &self.values);
                        match presets::format_preset_json(&ov) {
                            Ok(text) => {
                                self.preset_modal = Some(PresetModal::Share {
                                    text,
                                    error: String::new(),
                                    status: String::new(),
                                });
                            }
                            Err(e) => self.message = e,
                        }
                    }
                });
                ui.separator();
                ui.heading("Options");
                if self.props.is_empty() {
                    ui.label("This wallpaper has no options.");
                    return;
                }
                egui::Grid::new("props").num_columns(2).striped(true).max_col_width(160.0).show(ui, |ui| {
                    for p in &self.props {
                        if p.condition.as_deref().is_some_and(|c| !model::condition_holds(c, &self.values)) {
                            continue;
                        }
                        if p.kind == Kind::Label {
                            ui.add(egui::Label::new(egui::RichText::new(&p.label).strong()).wrap());
                            ui.end_row();
                            continue;
                        }
                        let l = ui.add(egui::Label::new(&p.label).wrap());
                        let v = self.values.entry(p.key.clone()).or_insert_with(|| p.default.clone());
                        let r = prop_editor(ui, p, v).labelled_by(l.id);
                        first = first.or(Some(r.id));
                        if matches!(p.kind, Kind::Slider { .. }) {
                            self.sliders.insert(r.id);
                        }
                        if r.clicked() && matches!(p.kind, Kind::File(_) | Kind::Dir) {
                            pick = Some((p.key.clone(), p.label.clone(), match &p.kind { Kind::File(t) => Some(t.clone()), _ => None }));
                        }
                        ui.end_row();
                    }
                });
            });
        });
        self.areas[OPTIONS] = first.or(apply).map(|id| (id, panel.response.rect));
        if let Some((key, title, file_type)) = pick.filter(|_| self.prop_pick.is_none()) {
            self.prop_pick = Some((key, spawn_pick(ctx.clone(), title, file_type)));
        }
        if let Some(r) = action {
            self.report(r);
        }
    }

    fn grid(&mut self, ctx: &egui::Context) {
        let mut clicked = None;
        let mut entry = None;
        let panel = egui::CentralPanel::default().show(ctx, |ui| {
            if self.items.is_empty() {
                ui.label(format!("No wallpapers or Wallpaper Engine folder found. If it is installed somewhere else, pick its folder in Settings, for example {WE_EXAMPLE}"));
                return;
            }
            let shown = filter::apply(&self.items, &self.metas, &self.filter);
            if shown.is_empty() {
                ui.label("No wallpapers match the current filters.");
                return;
            }
            let cols = ((ui.available_width() + 8.0) / 206.0).floor().max(1.0) as usize;
            egui::ScrollArea::vertical().show(ui, |ui| {
                for row in shown.chunks(cols) {
                    ui.horizontal(|ui| {
                        for it in row {
                            let sel = self.selected.as_deref() == Some(it.id.as_str());
                            let playing = self.status.plays(&it.id);
                            let fill = if sel { ui.visuals().selection.bg_fill } else { ui.visuals().faint_bg_color };
                            let r = egui::Frame::group(ui.style())
                                .fill(fill)
                                .show(ui, |ui| {
                                    ui.set_width(180.0);
                                    ui.vertical(|ui| {
                                        ui.vertical_centered(|ui| {
                                            match self.thumbs.get(&it.id) {
                                                Some(t) => ui.add(egui::Image::new(t).fit_to_exact_size(egui::vec2(180.0, 135.0))),
                                                None => ui.add_sized([180.0, 135.0], egui::Label::new("No preview")),
                                            };
                                        });
                                        let mut title = egui::RichText::new(&it.title);
                                        if !it.supported {
                                            title = title.weak();
                                        }
                                        ui.add(egui::Label::new(title).truncate());
                                        let sub = if playing { format!("{}  ·  playing", it.kind) } else { it.kind.clone() };
                                        ui.label(egui::RichText::new(sub).small());
                                    });
                                })
                                .response
                                .rect;
                            let r = ui.interact(r, egui::Id::new(("card", &it.id)), egui::Sense::click());
                            r.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, it.supported, sel, &it.title));
                            if sel || entry.is_none() {
                                entry = Some(r.id);
                            }
                            if r.gained_focus() {
                                r.scroll_to_me(None);
                            }
                            if r.clicked() {
                                // Enter on a focused card plays it, as a double click does
                                let enter = r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                clicked = Some((it.id.clone(), enter && it.supported));
                            }
                            if r.double_clicked() && it.supported {
                                clicked = Some((it.id.clone(), true));
                            }
                        }
                    });
                }
            });
        });
        self.areas[GRID] = entry.map(|id| (id, panel.response.rect));
        if let Some((id, play)) = clicked {
            self.select(ctx, &id);
            if play {
                let r = self.play(ctx, &id);
                self.report(r);
            }
        }
    }
}

/// Whether a text field (or a number field being typed into) has focus; egui's `wants_keyboard_input` is true for any focused widget.
fn typing(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused()).is_some_and(|id| egui::text_edit::TextEditState::load(ctx, id).is_some())
}

impl App {
    /// The area holding the focused widget, and whether it is inside that area's window.
    /// Windows are found by layer; panels and buttons by the centre of the widget's visible part.
    fn focused_area(&self, ctx: &egui::Context) -> Option<(usize, bool)> {
        let r = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id))?;
        if let Some(&(i, _)) = self.windows.iter().find(|w| w.1 == r.layer_id) {
            return Some((i, true));
        }
        let p = r.interact_rect.center();
        if self.filter_extra_rect.is_some_and(|rect| rect.contains(p)) {
            return Some((FILTER, false));
        }
        (0..self.areas.len()).find(|&i| self.areas[i].is_some_and(|a| a.1.contains(p))).map(|i| (i, false))
    }

    fn act(&mut self, ctx: &egui::Context, a: Action) {
        match a {
            Action::NextArea | Action::PrevArea => {
                let current = self.focused_area(ctx);
                let present = self.areas.map(|a| a.is_some());
                let target = match current {
                    // From the top-bar button of an open window, Tab goes into the window.
                    Some((i, false)) if a == Action::NextArea && self.windows.iter().any(|w| w.0 == i) => Some(i),
                    _ => keys::next_area(&present, current.map(|c| c.0), a == Action::PrevArea),
                };
                if let Some(i) = target {
                    let id = self.areas[i].unwrap().0;
                    ctx.memory_mut(|m| m.request_focus(id));
                }
            }
            Action::Back => match keys::back_step(self.inside.is_some(), typing(ctx), ctx.memory(|m| m.any_popup_open()), self.selected.is_some(), self.show_settings) {
                BackStep::LeaveControl => self.inside = None,
                BackStep::StopTyping => ctx.memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                }),
                BackStep::ClosePopup => ctx.memory_mut(|m| m.close_popup()),
                BackStep::ClosePanel => self.selected = None,
                BackStep::CloseSettings => self.toggle_settings(ctx, false),
                BackStep::OpenSettings => self.toggle_settings(ctx, true),
            },
            Action::StartDaemon => {
                let r = self.start();
                self.report(r);
            }
            Action::StopDaemon if self.status.running => {
                let r = self.stop();
                self.report(r);
            }
            _ => {}
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(a) = self.capturing {
            let key = raw.events.iter().find_map(|e| match e {
                egui::Event::Key { key, pressed: true, modifiers, .. } => Some(Shortcut::new(*key, *modifiers)),
                _ => None,
            });
            raw.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)));
            if let Some(s) = key {
                self.settings.keys.bind(a, s);
                self.capturing = None;
            }
            return;
        }
        if let Some(i) = self.capturing_hotkey {
            let pressed = raw.events.iter().find_map(|e| match e {
                egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => {
                    // Super/Command cannot be captured directly; never collapse Super+Shift+key into Shift+key.
                    if modifiers.mac_cmd || (modifiers.command && !modifiers.ctrl) {
                        None
                    } else {
                        Some(Shortcut::new(keys::unshifted(*key, *physical_key, *modifiers), *modifiers))
                    }
                }
                _ => None,
            });
            raw.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)));
            // Esc alone gives up; any other key without a modifier cannot be a hotkey, so it is waited out.
            match pressed.map(|s| (s.key, keys::global_trigger(&s.text()))) {
                Some((_, Some(trigger))) => {
                    if let Some(h) = self.settings.hotkeys.get_mut(i) {
                        h.trigger = trigger;
                    }
                    self.capturing_hotkey = None;
                }
                Some((egui::Key::Escape, None)) => self.capturing_hotkey = None,
                _ => {}
            }
            return;
        }
        for e in &raw.events {
            match e {
                egui::Event::Key { pressed: true, .. } => self.by_keys = true,
                egui::Event::PointerButton { pressed: true, .. } => self.by_keys = false,
                _ => {}
            }
        }
        let focused = ctx.memory(|m| m.focused());
        let f = keys::Focus {
            typing: typing(ctx),
            on_slider: focused.is_some_and(|id| self.sliders.contains(&id)),
            inside: focused.is_some() && self.inside == focused,
        };
        let (acts, inside) = keys::translate(&mut raw.events, &self.keys, f);
        // Outside the grid, Up/Down step through controls in order (egui's Tab), so spatial moves skip none.
        if self.focused_area(ctx).map(|c| c.0) != Some(GRID) {
            for e in &mut raw.events {
                if let egui::Event::Key { key: k @ (egui::Key::ArrowUp | egui::Key::ArrowDown), modifiers, .. } = e {
                    *modifiers = egui::Modifiers { shift: *k == egui::Key::ArrowUp, ..Default::default() };
                    *k = egui::Key::Tab;
                }
            }
        }
        self.inside = if inside { focused } else { None };
        self.queued.extend(acts);
    }

    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        for a in std::mem::take(&mut self.queued) {
            self.act(ctx, a);
        }
        self.areas = [None; 8];
        self.filter_extra_rect = None;
        self.windows.clear();
        self.sliders.clear();
        while let Ok((id, img)) = self.rx.try_recv() {
            let t = ctx.load_texture(&id, img, egui::TextureOptions::LINEAR);
            self.thumbs.insert(id, t);
        }
        while let Ok((id, res)) = self.res_rx.try_recv() {
            if let Some(meta) = self.metas.get_mut(&id) {
                meta.resolution = res;
                meta.resolution_done = true;
            }
        }
        match self.pending.as_ref().map(Receiver::try_recv) {
            Some(Ok(r)) => {
                self.pending = None;
                self.report(r);
                self.refresh_status();
            }
            Some(Err(TryRecvError::Disconnected)) => self.pending = None,
            _ => {}
        }
        if self.polled.elapsed() >= Duration::from_secs(2) {
            self.children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
            self.refresh_status();
            self.polled = Instant::now();
        }
        ctx.request_repaint_after(Duration::from_secs(2));
        self.top_bar(ctx);
        self.status_bar(ctx);
        self.settings_window(ctx);
        self.playlists_window(ctx);
        self.profiles_window(ctx);
        self.preset_window(ctx);
        self.details(ctx);
        self.grid(ctx);
        if let Some(r) = ctx.memory(|m| m.focused()).filter(|_| self.by_keys).and_then(|id| ctx.read_response(id)) {
            let stroke = egui::Stroke::new(2.0_f32, ctx.style().visuals.selection.stroke.color);
            ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("focus_ring"))).rect_stroke(r.rect.expand(2.0), 3.0, stroke, egui::StrokeKind::Outside);
        }
    }
}

/// `--settings` opens the app on its Settings, as the tray menu does.
fn opens_settings(mut args: impl Iterator<Item = String>) -> bool {
    args.any(|a| a == "--settings")
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1060.0, 680.0]).with_app_id("rust-lwpe-gui").with_title("rust-lwpe"),
        vsync: false,
        ..Default::default()
    };
    eframe::run_native("rust-lwpe", options, Box::new(|cc| {
        let mut app = App::new(&cc.egui_ctx);
        if opens_settings(std::env::args().skip(1)) {
            app.toggle_settings(&cc.egui_ctx, true);
        }
        Ok(Box::new(app))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >> "$d/log"
case "$1" in
status) [ -f "$d/up" ] || { echo "rust-lwpe: daemon not reachable" >&2; exit 1; }
        echo "{\"playing\":$(cat "$d/playing" 2>/dev/null || echo null),\"rss_kb\":2048,\"layer\":\"background\",\"screens\":$(cat "$d/screens" 2>/dev/null || echo [])}" ;;
daemon) touch "$d/up"; while [ -f "$d/up" ]; do sleep 0.05; done ;;
quit) rm -f "$d/up" ;;
play) [ -f "$d/up" ] || exit 1; echo "\"$2\"" > "$d/playing" ;;
playlist) [ -f "$d/up" ] || exit 1 ;;
profile) [ -f "$d/up" ] || exit 1 ;;
mute|flip|copy|swap) [ -f "$d/up" ] || exit 1 ;;
esac
"#;

    fn fake_cli(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_gui_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("rust-lwpe");
        // Create the script in a short-lived child process so this test process never holds an
        // open writable fd to `cli` across another thread's `fork()`, preventing Linux `ETXTBSY`.
        let out = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
            .arg(&cli)
            .arg(FAKE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "fake_cli writer failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        (dir, cli)
    }

    #[test]
    fn settings_argument_opens_settings() {
        let opens = |args: &[&str]| opens_settings(args.iter().map(|a| a.to_string()));
        assert!(opens(&["--settings"]));
        assert!(!opens(&[]));
        assert!(!opens(&["settings"]));
    }

    #[test]
    fn toggle_starts_daemon_plays_selection_and_stops_it() {
        let (dir, cli) = fake_cli("toggle");
        let mut app = App::with_cli(cli);
        app.items = vec![Item { id: "42".into(), kind: "scene".into(), title: "T".into(), supported: true, path: dir.clone(), sound: true, mouse: true, particles: false, audio: false, aspect: None, align: true }];
        app.selected = Some("42".into());
        let ctx = egui::Context::default();
        assert_eq!(app.toggle(&ctx), Ok(()));
        assert_eq!(app.pending.take().unwrap().recv().unwrap(), Ok(()));
        app.refresh_status();
        assert!(app.status.running);
        assert_eq!(app.status.playing.as_deref(), Some("42"));
        assert_eq!(app.toggle(&ctx), Ok(()));
        assert!(!app.status.running);
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert!(log.lines().any(|l| l == "daemon"));
        assert!(log.lines().any(|l| l == "play 42"));
        assert!(log.lines().any(|l| l == "quit"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn play_on_a_screen_and_saving_options_replays_on_every_own_screen_showing_it() {
        let (dir, cli) = fake_cli("screens");
        let screens = r#"[{"name":"eDP-1","key":"A","mode":"own","anchor":"eDP-1","playing":"42"},{"name":"DP-1","key":"B","mode":"duplicate","of":"A","anchor":"eDP-1","playing":"42"},{"name":"DP-2","key":"C","mode":"own","anchor":"DP-2","playing":"42"}]"#;
        std::fs::write(dir.join("screens"), screens).unwrap();
        let mut app = App::with_cli(cli);
        app.items = vec![Item { id: "42".into(), kind: "scene".into(), title: "T".into(), supported: true, path: dir.clone(), sound: true, mouse: true, particles: false, audio: false, aspect: None, align: true }];
        app.play_on = Some("DP-2".into());
        let ctx = egui::Context::default();
        assert_eq!(app.play(&ctx, "42"), Ok(()));
        assert_eq!(app.pending.take().unwrap().recv().unwrap(), Ok(()));
        app.refresh_status();
        app.select(&ctx, "42");
        assert_eq!(app.save_props(&ctx, false), Ok(()));
        assert_eq!(app.pending.take().unwrap().recv().unwrap(), Ok(()));
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        let plays: Vec<&str> = log.lines().filter(|l| l.starts_with("play")).collect();
        assert_eq!(plays, ["play 42 --output DP-2", "play 42 --output eDP-1", "play 42 --output DP-2"]);
        app.stop().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn load_rule_targets_list_what_is_installed_and_keep_a_missing_one() {
        let item = |id: &str, supported| Item { id: id.into(), kind: "scene".into(), title: format!("T{id}"), supported, path: PathBuf::new(), sound: false, mouse: false, particles: false, audio: false, aspect: None, align: true };
        let items = [item("1", true), item("2", false)];
        let playlists = ["Mix".to_string()];
        let profile = profiles::LocalProfile { name: "Work".into(), displays: Default::default(), screens: Default::default(), playlists: Default::default(), options: Default::default() };
        let rule = |action: &str, file: &str| model::ApplicationRule { action: action.into(), file: file.into(), ..Default::default() };
        let targets = |rule: &model::ApplicationRule| rule_targets(rule, &items, &playlists, std::slice::from_ref(&profile));
        let pair = |file: &str, label: &str| (file.to_string(), label.to_string());

        assert_eq!(targets(&rule("loadwallpaper", "1")), [pair("1", "T1 (1)")]);
        assert_eq!(targets(&rule("loadwallpaper", "/w/gone")), [pair("/w/gone", "/w/gone"), pair("1", "T1 (1)")]);
        assert_eq!(targets(&rule("loadplaylist", "")), [pair("Mix", "Mix")]);
        assert_eq!(targets(&rule("loadprofile", "Gone")), [pair("Gone", "Gone"), pair("Work", "Work")]);

        assert_eq!(rule_target_label(&rule("loadwallpaper", ""), &items), "Choose…");
        assert_eq!(rule_target_label(&rule("loadwallpaper", "1"), &items), "T1 (1)");
        // A playlist may be named like a wallpaper id.
        assert_eq!(rule_target_label(&rule("loadplaylist", "1"), &items), "1");
    }

    #[test]
    fn new_playlist_is_saved_and_play_sends_it_to_the_play_on_screen() {
        let (dir, cli) = fake_cli("playlist");
        std::fs::write(dir.join("screens"), r#"[{"name":"eDP-1","key":"A","anchor":"eDP-1"},{"name":"DP-2","key":"C","anchor":"DP-2"}]"#).unwrap();
        let mut app = App::with_cli(cli);
        app.playlists_dir = dir.join("pl");
        assert!(app.new_playlist("a/b").is_err());
        assert_eq!(app.new_playlist("Night mix"), Ok(()));
        assert_eq!(app.playlist_names, ["Night mix"]);
        assert!(app.new_playlist("Night mix").is_err(), "names are unique");
        model::add_entry(&mut app.editing.as_mut().unwrap().1, Path::new("/w/42"));
        app.play_on = Some("DP-2".into());
        let ctx = egui::Context::default();
        assert_eq!(app.play_playlist(&ctx), Ok(()));
        assert_eq!(app.pending.take().unwrap().recv().unwrap(), Ok(()));
        let saved = model::read_json(&dir.join("pl/Night mix.json"));
        assert_eq!(saved["items"][0]["file"], "/w/42/project.json");
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert!(log.lines().any(|l| l == "playlist Night mix --output DP-2"), "{log}");
        app.delete_playlist();
        assert!(app.playlist_names.is_empty() && app.editing.is_none());
        app.stop().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn saving_a_playlist_resends_it_to_own_screens_following_it() {
        let (dir, cli) = fake_cli("plsave");
        std::fs::write(dir.join("up"), "").unwrap();
        std::fs::write(dir.join("screens"), r#"[{"name":"eDP-1","anchor":"eDP-1","playlist":"Mix"},{"name":"DP-1","anchor":"eDP-1","playlist":"Mix"},{"name":"DP-2","anchor":"DP-2"}]"#).unwrap();
        let mut app = App::with_cli(cli);
        app.playlists_dir = dir.join("pl");
        app.refresh_status();
        app.editing = Some(("Mix".into(), model::new_playlist("Mix")));
        let ctx = egui::Context::default();
        assert_eq!(app.save_playlist(&ctx), Ok(()));
        assert_eq!(app.pending.take().unwrap().recv().unwrap(), Ok(()));
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert_eq!(log.lines().filter(|l| l.starts_with("playlist")).collect::<Vec<_>>(), ["playlist Mix --output eDP-1"]);
        assert!(dir.join("pl/Mix.json").is_file());
        app.stop().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn playlist_entry_presets_promote_preserve_and_clear_cleanly() {
        let mut pl = serde_json::json!({
            "name": "Mix",
            "settings": {"delay": 60, "mode": "daytime", "order": "sorted"},
            "items": [
                "C:/Steam/workshop/content/431960/111/project.json",
                {"file": "/w/222/project.json", "daytimeend": 0.5}
            ]
        });
        // Keeping Default on a string item leaves it as a bare string.
        set_entry_preset(&mut pl, 0, None);
        assert!(pl["items"][0].is_string());
        assert_eq!(entry_preset(&pl["items"][0]), None);

        // Selecting a valid preset promotes a string item to an object.
        set_entry_preset(&mut pl, 0, Some("Night"));
        assert_eq!(pl["items"][0], serde_json::json!({
            "file": "C:/Steam/workshop/content/431960/111/project.json",
            "preset": "Night"
        }));
        assert_eq!(entry_preset(&pl["items"][0]), Some("Night"));

        // Invalid or oversized preset names are ignored.
        set_entry_preset(&mut pl, 0, Some("../evil"));
        assert_eq!(pl["items"][0].get("preset"), None);
        let too_long = "x".repeat(MAX_PLAYLIST_PRESET_NAME_BYTES + 1);
        set_entry_preset(&mut pl, 0, Some(&too_long));
        assert_eq!(pl["items"][0].get("preset"), None);

        // Object items preserve daytimeend when setting or clearing preset.
        set_entry_preset(&mut pl, 1, Some("Warm"));
        assert_eq!(pl["items"][1]["daytimeend"], 0.5);
        assert_eq!(entry_preset(&pl["items"][1]), Some("Warm"));
        set_entry_preset(&mut pl, 1, None);
        assert_eq!(pl["items"][1]["daytimeend"], 0.5);
        assert_eq!(pl["items"][1].get("preset"), None);
    }

    #[test]
    fn playlist_entry_day_night_tag_keeps_every_other_field() {
        let mut pl = serde_json::json!({"items": [
            "/w/111/project.json",
            {"file": "/w/222/project.json", "daytimeend": 0.5, "preset": "Warm", "extra": 1}
        ]});
        let before = pl.clone();
        set_entry_night(&mut pl, 0, false);
        set_entry_night(&mut pl, 9, true);
        assert_eq!(pl, before, "Day on a bare path, or no such entry, changes nothing");

        set_entry_night(&mut pl, 0, true);
        set_entry_night(&mut pl, 1, true);
        assert_eq!(pl["items"][0], serde_json::json!({"file": "/w/111/project.json", "tag": "night"}));
        assert_eq!(pl["items"][1], serde_json::json!({"file": "/w/222/project.json", "daytimeend": 0.5, "preset": "Warm", "extra": 1, "tag": "night"}));
        assert!(entry_is_night(&pl["items"][1]));
        set_entry_preset(&mut pl, 1, None);
        assert!(entry_is_night(&pl["items"][1]), "changing the preset keeps the tag");
        set_entry_night(&mut pl, 0, false);
        model::move_entry(&mut pl, 0, 1);
        assert!(entry_is_night(&pl["items"][0]) && !entry_is_night(&pl["items"][1]), "a moved entry takes its tag");

        set_entry_night(&mut pl, 0, false);
        assert!(pl["items"][0].get("tag").is_none());
        assert_eq!(pl["items"][0]["extra"], 1);
    }

    #[test]
    fn showing_day_and_night_settings_writes_nothing() {
        for settings in [
            serde_json::json!({"mode": "daynight"}),
            serde_json::json!({"mode": "daynight", "daynightsource": "location"}),
            serde_json::json!({"mode": "daynight", "daynightsource": "location", "latitude": 31.9539, "longitude": 35.9106, "sunrise": 0, "sunset": 1439}),
            serde_json::json!({"mode": "daynight", "daynightsource": "theme", "daynighttiming": "never"}),
        ] {
            let mut s = settings.clone();
            let ctx = egui::Context::default();
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| daynight_settings(ui, &mut s));
            });
            assert_eq!(s, settings);
        }
    }

    #[test]
    fn showing_transition_settings_writes_nothing() {
        for settings in [
            serde_json::json!({"mode": "timer", "delay": 60}),
            serde_json::json!({"transition": "-2"}),
            serde_json::json!({"transition": "unknown", "transitiontime": "fast"}),
            serde_json::json!({"transition": "13", "transitiontime": 9000}),
            serde_json::json!({"transition": "random", "transitiontime": 1234}),
            serde_json::json!({"transition": "0", "transitiontime": 650.5}),
            serde_json::json!({"transition": "random", "transitionpool": []}),
            serde_json::json!({"transition": "random", "transitionpool": ["3", "x", "3"]}),
        ] {
            let mut s = settings.clone();
            let ctx = egui::Context::default();
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| transition_settings(ui, &mut s));
            });
            assert_eq!(s, settings);
        }
    }

    #[test]
    fn transitions_match_wallpaper_engine_ids_and_default_to_none() {
        assert_eq!(TRANSITION_EFFECTS, 27);
        for (i, (v, _)) in TRANSITIONS[3..].iter().enumerate() {
            assert_eq!(*v, i.to_string());
        }
        assert_eq!(TRANSITIONS[3].1, "Fade");
        assert_eq!(TRANSITIONS[29].1, "Boilover");
        assert_eq!(playlist_transition(&serde_json::json!({})), "none");
        assert_eq!(playlist_transition(&serde_json::json!({"transition": 5})), "none");
        assert_eq!(playlist_transition(&serde_json::json!({"transition": "-2"})), "-2");
        assert_eq!(playlist_transition(&serde_json::json!({"transition": "26"})), "26");
        assert_eq!(transition_ms(&serde_json::json!({})), 1500);
        assert_eq!(transition_ms(&serde_json::json!({"transitiontime": 9000})), 3000);
        assert_eq!(transition_ms(&serde_json::json!({"transitiontime": -5})), 0);
        assert_eq!(transition_ms(&serde_json::json!({"transitiontime": 1234.9})), 1234);
        assert_eq!(transition_ms(&serde_json::json!({"transitiontime": "1000"})), 1500);
    }

    #[test]
    fn transition_pool_enable_all_drops_the_key_and_keeps_every_other_setting() {
        let mut s = serde_json::json!({
            "mode": "daynight", "delay": 30, "order": "sorted", "daynighttiming": "never", "daynightsource": "location",
            "latitude": 1.5, "longitude": 2.5, "sunrise": 400, "sunset": 1100, "transition": "random", "transitiontime": 650, "extra": {"k": 1}
        });
        let before = s.clone();
        assert_eq!(transition_pool(&s), [true; TRANSITION_EFFECTS], "no key: all enabled");

        set_transition_pool(&mut s, &[false; TRANSITION_EFFECTS]);
        assert_eq!(s["transitionpool"], serde_json::json!([]), "Disable all");
        assert_eq!(transition_pool(&s), [false; TRANSITION_EFFECTS]);

        let mut some = [false; TRANSITION_EFFECTS];
        (some[0], some[13], some[26]) = (true, true, true);
        set_transition_pool(&mut s, &some);
        assert_eq!(s["transitionpool"], serde_json::json!(["0", "13", "26"]));
        assert_eq!(transition_pool(&s), some);

        set_transition_pool(&mut s, &[true; TRANSITION_EFFECTS]);
        assert_eq!(s, before, "Enable all removes the key and nothing else changed");

        let read = transition_pool(&serde_json::json!({"transitionpool": ["26", "27", "-2", 4, "04", "26"]}));
        assert_eq!(read.iter().filter(|&&b| b).count(), 1);
        assert!(read[26]);
    }

    #[test]
    fn playlist_modes_and_dayofweek_labels_match_wallpaper_engine() {
        assert_eq!(playlist_mode(None), "timer");
        assert_eq!(playlist_mode(Some("unknown")), "timer");
        for (val, label) in PLAYLIST_MODES {
            assert_eq!(playlist_mode(Some(val)), val);
            assert_eq!(playlist_mode_label(val), label);
        }
        assert_eq!(dayofweek_label(1, 0), "Mon - Sun");
        assert_eq!(dayofweek_label(2, 0), "Mon - Wed");
        assert_eq!(dayofweek_label(2, 1), "Thu - Sun");
        assert_eq!(dayofweek_label(3, 0), "Mon - Tue");
        assert_eq!(dayofweek_label(3, 1), "Wed - Thu");
        assert_eq!(dayofweek_label(3, 2), "Fri - Sun");
        assert_eq!(dayofweek_label(7, 0), "Mon");
        assert_eq!(dayofweek_label(7, 6), "Sun");
        assert_eq!(dayofweek_label(8, 7), "Unused (max 7)");
    }

    #[test]
    fn scaling_options_show_for_scenes_and_videos_but_not_web() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent"));
        let item = |id: &str, kind: &str| Item { id: id.into(), kind: kind.into(), title: "T".into(), supported: true, path: "/nonexistent".into(), sound: true, mouse: true, particles: false, audio: false, aspect: None, align: true };
        app.items = vec![item("rust_lwpe_s", "scene"), item("rust_lwpe_v", "video"), item("rust_lwpe_w", "web")];
        for (id, want) in [("rust_lwpe_s", Some("_scaling")), ("rust_lwpe_v", Some("_scaling")), ("rust_lwpe_w", Some("_sound"))] {
            app.select(&egui::Context::default(), id);
            assert_eq!(app.props.first().map(|p| p.key.as_str()), want, "{id}");
            assert_eq!(app.props.iter().any(|p| p.key == "_mouse"), id == "rust_lwpe_s", "{id}");
        }
    }

    #[test]
    fn undrawable_lists_each_char_the_bundled_fonts_lack_once() {
        let mut checked = HashSet::new();
        assert_eq!(undrawable("⏲ Timer 🗓 Calendar — Café ⛅ 🟥 ⏲", &mut checked), ['⏲', '🗓', '🟥']);
        assert_eq!(undrawable("⏲ ⮛ Wind", &mut checked), ['⮛']);
    }

    #[test]
    fn selecting_a_wallpaper_checks_its_option_and_combo_labels_for_fonts() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_gui_labels_{}", std::process::id()));
        let options = serde_json::json!({"general": {"properties": {
            "timer": {"type": "bool", "text": "⏲ Timer", "value": true},
            "day": {"type": "combo", "text": "Day", "value": 1, "options": [{"label": "🗓 Daily", "value": 1}]}}}});
        model::write_json(&dir.join("project.json"), &options).unwrap();
        let mut app = App::with_cli(PathBuf::from("/nonexistent"));
        app.items = vec![Item { id: "42".into(), kind: "scene".into(), title: "T".into(), supported: true, path: dir.clone(), sound: true, mouse: true, particles: false, audio: false, aspect: None, align: true }];
        app.select(&egui::Context::default(), "42");
        assert!(app.font_chars.contains(&'⏲') && app.font_chars.contains(&'🗓'));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn play_reuses_running_daemon_and_reports_cli_errors() {
        let (dir, cli) = fake_cli("play");
        let mut app = App::with_cli(cli);
        let ctx = egui::Context::default();
        let play = |app: &mut App, id| {
            assert_eq!(app.play(&ctx, id), Ok(()));
            let r = app.pending.take().expect("play runs in the background").recv().unwrap();
            app.refresh_status();
            r
        };
        assert_eq!(play(&mut app, "7"), Ok(()));
        assert_eq!(play(&mut app, "8"), Ok(()));
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert_eq!(log.lines().filter(|l| *l == "daemon").count(), 1);
        assert_eq!(app.status.playing.as_deref(), Some("8"));
        app.stop().unwrap();
        assert!(App::with_cli(dir.join("missing")).cli(&["status"]).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn info_tip_is_focusable_and_not_clickable() {
        let ctx = egui::Context::default();
        let mut resp = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                resp = Some(info_tip(ui, "Explanation text."));
            });
        });
        let resp = resp.expect("info_tip ran");
        assert!(resp.sense.is_focusable());
        assert!(!resp.sense.senses_click());
        assert!(resp.rect.width() > 0.0 && resp.rect.height() > 0.0);
    }

    #[test]
    fn settings_window_renders_ssao_dropdown() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app.settings.ssao = "ultra".into();
        app.show_settings = true;
        let ctx = egui::Context::default();
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 4000.0));
        let mut texts = vec![];
        for _ in 0..3 {
            let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| app.settings_window(ctx));
            texts = painted_texts(&out.shapes);
        }
        assert!(texts.iter().any(|(t, ..)| t == "Ambient occlusion (SSAO)"), "missing SSAO label");
        assert!(texts.iter().any(|(t, ..)| t == "Ultra"), "missing selected SSAO value");
    }

    #[test]
    fn settings_window_shows_the_volumetric_lighting_level() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app.settings.volumetrics = "low".into();
        app.settings.shadows = "disabled".into();
        app.show_settings = true;
        let ctx = egui::Context::default();
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 4000.0));
        let mut texts = vec![];
        for _ in 0..3 {
            let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| app.settings_window(ctx));
            texts = painted_texts(&out.shapes);
        }
        for want in ["Volumetric lighting", "Low"] {
            assert!(texts.iter().any(|(t, ..)| t == want), "missing {want}");
        }
    }

    /// Every painted text as `(text, its rect, the rect it is clipped to)`.
    fn painted_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect, egui::Rect)> {
        fn walk(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<(String, egui::Rect, egui::Rect)>) {
            match shape {
                egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.visual_bounding_rect(), clip)),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, out)),
                _ => {}
            }
        }
        let mut out = vec![];
        shapes.iter().for_each(|s| walk(&s.shape, s.clip_rect, &mut out));
        out
    }

    #[test]
    fn application_rule_rows_show_whole_app_names_at_half_screen_width() {
        const APPS: [&str; 4] = ["blender", "gnome-terminal", "org.kde.dolphin", "steam_app_1245620"];
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app.settings = Settings {
            // The widest condition and actions, with and without a target list.
            application_rules: APPS
                .iter()
                .zip(["stop", "loadwallpaper", "loadplaylist", "loadprofile"])
                .map(|(name, action)| model::ApplicationRule { app: name.to_string(), condition: "audio".into(), action: action.into(), ..Default::default() })
                .collect(),
            ..Default::default()
        };
        app.show_settings = true;
        let ctx = egui::Context::default();
        // Opens the collapsed sections, hence the tall screen.
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 4000.0));
        let mut texts = vec![];
        // The grid and the window settle on their sizes over the first frames.
        for _ in 0..5 {
            let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| app.settings_window(ctx));
            texts = painted_texts(&out.shapes);
        }
        let shown = |text: &str| texts.iter().filter(|t| t.0 == text).cloned().collect::<Vec<_>>();
        let mut whole = vec![];
        for name in APPS {
            whole.extend(shown(name));
        }
        assert_eq!(whole.len(), APPS.len());
        let remove = shown("Remove");
        assert_eq!(remove.len(), APPS.len());
        whole.extend(remove);
        for (text, rect, clip) in whole {
            let visible = clip.intersect(screen).x_range();
            assert!(visible.contains(rect.left()) && visible.contains(rect.right()), "{text} spans {:?} but only {visible:?} shows", rect.x_range());
        }
    }

    #[test]
    fn a_waiting_hotkey_takes_the_next_combination_and_esc_gives_up() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app.settings = Settings { hotkeys: vec![model::Hotkey { id: "pause".into(), ..Default::default() }], ..Default::default() };
        let ctx = egui::Context::default();
        let press = |app: &mut App, key, physical_key, modifiers| {
            let mut raw = egui::RawInput { events: vec![egui::Event::Key { key, physical_key, pressed: true, repeat: false, modifiers }, egui::Event::Text("x".into())], ..Default::default() };
            eframe::App::raw_input_hook(app, &ctx, &mut raw);
            assert!(raw.events.is_empty(), "nothing else sees the keys");
        };
        app.capturing_hotkey = Some(0);
        press(&mut app, egui::Key::P, None, egui::Modifiers::NONE);
        assert_eq!((app.capturing_hotkey, app.settings.hotkeys[0].trigger.as_str()), (Some(0), ""));
        press(&mut app, egui::Key::Exclamationmark, Some(egui::Key::Num1), egui::Modifiers::CTRL | egui::Modifiers::SHIFT);
        assert_eq!((app.capturing_hotkey, app.settings.hotkeys[0].trigger.as_str()), (None, "Ctrl+Shift+1"));
        app.capturing_hotkey = Some(0);
        press(&mut app, egui::Key::Escape, None, egui::Modifiers::NONE);
        assert_eq!((app.capturing_hotkey, app.settings.hotkeys[0].trigger.as_str()), (None, "Ctrl+Shift+1"));
    }

    #[test]
    fn showing_global_hotkeys_lists_every_action_and_changes_nothing() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app.settings = Settings {
            hotkeys: [("mute", "Ctrl+M"), ("playlist:Night mix", "Super+N"), ("wallpaper:", "")].map(|(id, trigger)| model::Hotkey { id: id.into(), trigger: trigger.into() }).into(),
            ..Default::default()
        };
        let before = app.settings.clone();
        let ctx = egui::Context::default();
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 2000.0));
        let mut texts = vec![];
        for _ in 0..5 {
            let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.hotkeys_ui(ui));
            });
            texts = painted_texts(&out.shapes);
        }
        assert_eq!(app.settings, before);
        let shown = |text: &str| texts.iter().filter(|t| t.0 == text).count();
        for (_, name) in model::HOTKEY_ACTIONS {
            assert_eq!(shown(name), 1, "{name}");
        }
        for text in ["Global hotkeys (2)", "Ctrl+M", "Choose playlist", "Night mix", "Super+N", "Choose wallpaper", "Set its keys"] {
            assert!(shown(text) > 0, "{text}");
        }
        assert_eq!(shown("Remove"), 2);
    }

    #[test]
    fn save_and_load_profile_sends_profile_command_to_daemon() {
        let (dir, cli) = fake_cli("profile");
        std::fs::write(dir.join("up"), "").unwrap();
        std::fs::write(dir.join("screens"), r#"[{"name":"eDP-1","key":"Acme L","mode":"own","anchor":"eDP-1","playing":"42","playlist":"Focus"}]"#).unwrap();
        let wallpapers_dir = dir.join("wallpapers");
        std::fs::create_dir_all(&wallpapers_dir).unwrap();
        std::fs::write(wallpapers_dir.join("42.json"), r#"{"_volume":80,"accent":"blue"}"#).unwrap();
        std::fs::write(wallpapers_dir.join("999.json"), r#"{"_volume":10}"#).unwrap();
        let mut app = App::with_cli(cli);
        app.profiles_dir = dir.join("profiles");
        app.wallpapers_dir = wallpapers_dir.clone();
        app.refresh_status();
        assert_eq!(app.save_current_profile("Work"), Ok(()));
        assert_eq!(app.profile_selected.as_deref(), Some("Work"));
        let saved = model::read_json(&dir.join("profiles/Work.json"));
        assert_eq!(saved["displays"]["Acme L"]["mode"], "own");
        assert_eq!(saved["screens"]["Acme L"], "42");
        assert_eq!(saved["playlists"]["Acme L"], "Focus");
        assert_eq!(saved["options"]["42"], serde_json::json!({"_volume": 80, "accent": "blue"}));

        std::fs::write(wallpapers_dir.join("42.json"), r#"{"_volume":5}"#).unwrap();
        let ctx = egui::Context::default();
        assert!(app.load_profile_cmd(&ctx, "../evil").is_err());
        assert_eq!(app.load_profile_cmd(&ctx, "Work"), Ok(()));
        assert_eq!(app.pending.take().unwrap().recv().unwrap(), Ok(()));
        assert_eq!(model::read_json(&wallpapers_dir.join("42.json")), serde_json::json!({"_volume": 80, "accent": "blue"}));
        assert_eq!(model::read_json(&wallpapers_dir.join("999.json")), serde_json::json!({"_volume": 10}));
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert!(log.lines().any(|l| l == "profile Work"), "{log}");
        app.stop().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn play_in_window_allows_scene_video_and_web() {
        assert!(can_play_in_window("scene"));
        assert!(can_play_in_window("video"));
        assert!(can_play_in_window("web"));
        assert!(!can_play_in_window("application"));
        assert!(!can_play_in_window(""));
    }

    #[test]
    fn play_in_window_command_uses_run_window_args() {
        assert_eq!(play_in_window_args("12345"), ["run", "12345", "--window"]);
        let cli = Path::new("/opt/rust-lwpe/rust-lwpe");
        let cmd = play_in_window_command(cli, "12345");
        assert_eq!(cmd.get_program(), cli.as_os_str());
        let args: Vec<&str> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, ["run", "12345", "--window"]);
    }

    #[test]
    fn resolve_cli_path_prefers_sibling_binary_and_falls_back_to_path() {
        let dir = std::env::temp_dir().join(format!("rust_lwpe_gui_cli_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rust-lwpe-gui");
        assert_eq!(resolve_cli_path(Some(&exe)), PathBuf::from("rust-lwpe"));
        assert_eq!(resolve_cli_path(None), PathBuf::from("rust-lwpe"));
        let sibling = dir.join("rust-lwpe");
        std::fs::write(&sibling, "").unwrap();
        assert_eq!(resolve_cli_path(Some(&exe)), sibling);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn play_in_window_rejects_unsupported_and_reports_spawn_errors() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        assert_eq!(app.play_in_window("42", "application"), Err("application wallpapers cannot play in a window.".to_string()));
        assert!(app.children.is_empty());
        let err = app.play_in_window("42", "scene").unwrap_err();
        assert!(err.starts_with("cannot play in window:"), "{err}");
        assert!(app.children.is_empty());
        let err = app.play_in_window("42", "web").unwrap_err();
        assert!(err.starts_with("cannot play in window:"), "{err}");
        assert!(app.children.is_empty());
    }

    #[test]
    fn play_in_window_spawns_cli_with_run_window_and_tracks_child() {
        let (dir, cli) = fake_cli("window");
        let mut app = App::with_cli(cli);
        assert_eq!(app.play_in_window("99", "scene"), Ok(()));
        assert_eq!(app.children.len(), 1);
        let status = app.children.pop().unwrap().wait().unwrap();
        assert!(status.success());
        assert_eq!(app.play_in_window("100", "web"), Ok(()));
        assert_eq!(app.children.len(), 1);
        let status = app.children.pop().unwrap().wait().unwrap();
        assert!(status.success());
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), ["run 99 --window", "run 100 --window"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fake_cli_concurrent_creation_and_execution_never_hits_etxtbsy() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|tid| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for iter in 0..8 {
                        let (dir, cli) = fake_cli(&format!("race_{tid}_{iter}"));
                        let _guard = TempDirGuard(dir.clone());
                        let mut child = play_in_window_command(&cli, "1")
                            .spawn()
                            .unwrap_or_else(|e| panic!("thread {tid} iter {iter} spawn failed: {e}"));
                        let status = child.wait().unwrap();
                        assert!(status.success(), "thread {tid} iter {iter} status: {status}");
                        let log = std::fs::read_to_string(dir.join("log")).unwrap();
                        assert_eq!(log.trim(), "run 1 --window");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn display_action_args_match_cli_syntax() {
        assert_eq!(mute_args("DP-1", true), ["mute", "on", "--output", "DP-1"]);
        assert_eq!(mute_args("eDP-1", false), ["mute", "off", "--output", "eDP-1"]);
        assert_eq!(copy_args("eDP-1", "DP-1"), ["copy", "eDP-1", "DP-1"]);
        assert_eq!(swap_args("eDP-1", "DP-1"), ["swap", "eDP-1", "DP-1"]);
        assert_eq!(flip_args("DP-1", true), ["flip", "on", "--output", "DP-1"]);
        assert_eq!(flip_args("DP-1", false), ["flip", "off", "--output", "DP-1"]);
        let args = |target: Target, edit: Edit| split_args(&split_target("DP-1", &target), &edit).join(" ");
        assert_eq!(args(Target::Monitor, Edit::Set(Split::Grid { cols: 2, rows: 1 })), "split 2x1 --output DP-1");
        assert_eq!(args(Target::Monitor, Edit::Set(Split::unsplit())), "split off --output DP-1");
        assert_eq!(args(Target::Region(1), Edit::Add(Direction::Vertical, 0.5)), "split v 0.5 --output DP-1#2");
        assert_eq!(args(Target::Path(vec![0, 1]), Edit::Move(0.325)), "split move 0.325 --output DP-1/L/R");
        assert_eq!(args(Target::Path(vec![]), Edit::Remove), "split remove --output DP-1");
    }

    #[test]
    fn displays_list_each_split_line_and_change_nothing_by_themselves() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app.settings = Settings::default();
        let status = r#"{"screens":[{"name":"DP-1#1","key":"Acme UW#1","physical_name":"DP-1","physical_key":"Acme UW","region":1,"mode":"own","anchor":"DP-1#1","size":[576,1080],
            "split":{"direction":"vertical","position":0.3,"second":{"direction":"horizontal","position":0.625}}}]}"#;
        app.status = model::parse_status(Some(status));
        let ctx = egui::Context::default();
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 1200.0));
        let show = |app: &mut App| {
            let mut texts = vec![];
            for _ in 0..3 {
                let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.displays_ui(ui, ctx));
                });
                texts = painted_texts(&out.shapes).into_iter().map(|t| t.0).collect();
            }
            texts
        };
        let texts = show(&mut app);
        for text in ["Custom", "Vertical, #1 | #2 to #3", "30%", "Horizontal, #2 | #3", "62.5%", "#3", "Add split line", "Remove all splits"] {
            assert!(texts.iter().any(|t| t == text), "{text}: {texts:?}");
        }
        assert!(app.settings.displays.is_null() && app.pending.is_none());

        // A line that was let go is moved in the settings (rounded to 0.1%) and by the daemon.
        app.moving_split = Some(("DP-1/R".into(), 0.4004));
        show(&mut app);
        assert_eq!(app.settings.displays["Acme UW"]["split"]["second"]["position"], 0.4);
        assert!(app.moving_split.is_none() && app.pending.is_some());

        // Closing settings clears any in-progress split drag.
        app.moving_split = Some(("DP-1/R".into(), 0.55));
        app.toggle_settings(&ctx, false);
        assert!(app.moving_split.is_none());
    }

    #[test]
    fn adding_a_split_line_preserves_shifted_of_targets_across_the_same_frame() {
        let mut app = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        let status = r#"{"screens":[
            {"name":"DP-1#1","key":"Acme UW#1","physical_name":"DP-1","physical_key":"Acme UW","region":1,"mode":"own","anchor":"DP-1#1","size":[1920,1080],"split":{"cols":2,"rows":1}},
            {"name":"DP-1#2","key":"Acme UW#2","physical_name":"DP-1","physical_key":"Acme UW","region":2,"mode":"own","anchor":"DP-1#2","size":[1920,1080],"split":{"cols":2,"rows":1}},
            {"name":"DP-2","key":"Acme B","physical_name":"DP-2","physical_key":"Acme B","mode":"duplicate","of":"Acme UW#2","anchor":"DP-1#2","size":[1920,1080]}
        ]}"#;
        app.status = model::parse_status(Some(status));
        app.settings.displays = serde_json::json!({
            "Acme UW": {"mode": "own", "split": {"cols": 2, "rows": 1}},
            "Acme UW#2": {"mode": "own", "muted": true},
            "Acme B": {"mode": "duplicate", "of": "Acme UW#2"}
        });
        let ctx = egui::Context::default();
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 1200.0));

        // Simulate adding a split line to DP-1#1 (shifting Acme UW#2 -> Acme UW#3) while screens is still the stale pre-edit snapshot.
        let s0 = app.status.screens[0].clone();
        model::edit_display_split(&mut app.settings.displays, &s0, &app.status.screens, &Target::Region(0), &Edit::Add(Direction::Horizontal, 0.5)).unwrap();
        assert_eq!(app.settings.displays["Acme B"]["of"], "Acme UW#3");
        let (_tx, rx) = std::sync::mpsc::channel();
        app.pending = Some(rx);

        for _ in 0..3 {
            let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.displays_ui(ui, ctx));
            });
        }
        // Rendering displays_ui against the stale screens snapshot must NOT overwrite Acme B's shifted `of` target.
        assert_eq!(app.settings.displays["Acme B"]["of"], "Acme UW#3");
        assert_eq!(app.settings.displays["Acme B"]["mode"], "duplicate");

        // Even once pending clears (before screens refreshes), passive rendering must not overwrite `of`.
        app.pending = None;
        let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.displays_ui(ui, ctx));
        });
        assert_eq!(app.settings.displays["Acme B"]["of"], "Acme UW#3");

        // Also click the live "Remove" button inside displays_ui so split_ui mutates displays and queues cmds
        // on the exact same frame the grid iterates the stale pre-edit screens snapshot (2 -> 1 shifts of -> "Acme UW").
        let mut app2 = App::with_cli(PathBuf::from("/nonexistent/rust-lwpe"));
        app2.status = model::parse_status(Some(status));
        app2.settings.displays = serde_json::json!({
            "Acme UW": {"mode": "own", "split": {"cols": 2, "rows": 1}},
            "Acme UW#2": {"mode": "own", "muted": true},
            "Acme B": {"mode": "duplicate", "of": "Acme UW#2"}
        });
        let ctx2 = egui::Context::default();
        ctx2.memory_mut(|m| m.set_everything_is_visible(true));
        let mut remove_pos = None;
        for _ in 0..2 {
            let out = ctx2.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app2.displays_ui(ui, ctx));
            });
            remove_pos = painted_texts(&out.shapes).into_iter().find(|t| t.0 == "Remove").map(|t| t.1.center());
        }
        let pos = remove_pos.expect("Remove button should be painted");
        let click = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
            ..Default::default()
        };
        let _ = ctx2.run(click, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app2.displays_ui(ui, ctx));
        });
        assert_eq!(app2.settings.displays["Acme B"]["of"], "Acme UW");
        assert!(app2.pending.is_some());

        // Clicking Save while a split command is pending must be disabled so settings cannot race ahead of the daemon.
        app2.show_settings = true;
        let ctx3 = egui::Context::default();
        let tall = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 2400.0));
        let mut save_pos = None;
        for _ in 0..3 {
            let out = ctx3.run(egui::RawInput { screen_rect: Some(tall), ..Default::default() }, |ctx| {
                app2.settings_window(ctx);
            });
            save_pos = painted_texts(&out.shapes).into_iter().find(|t| t.0 == "Save").map(|t| t.1.center());
        }
        let spos = save_pos.expect("Save button should be painted");
        let click_save = egui::RawInput {
            screen_rect: Some(tall),
            events: vec![
                egui::Event::PointerMoved(spos),
                egui::Event::PointerButton { pos: spos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: spos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
            ..Default::default()
        };
        let _ = ctx3.run(click_save, |ctx| {
            app2.settings_window(ctx);
        });
        assert!(app2.show_settings, "Save must stay disabled while pending is Some");
    }
}
