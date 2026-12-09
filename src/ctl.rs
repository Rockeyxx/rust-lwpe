//! Controller and daemon: library discovery, the control socket, and the commands
//! the CLI sends. The CLI process exits after each command.

use crate::engine::{Engine, Fullscreen};
use crate::render::Scaling;
use crate::vk::R;
use crate::wl::LayerLevel;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("rust-lwpe")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub fix_for_kde: bool,
    pub fps: f32,
    pub output: Option<String>,
    pub discrete_gpu: bool,
    pub wallpaper_engine: Option<PathBuf>,
    pub muted: bool,
    pub volume: f32,
    pub auto_mute: bool,
    pub mute_fullscreen: bool,
    pub fullscreen: Fullscreen,
}

impl Default for Settings {
    fn default() -> Self {
        Self { fix_for_kde: false, fps: 30.0, output: None, discrete_gpu: false, wallpaper_engine: None, muted: true, volume: 0.5, auto_mute: true, mute_fullscreen: true, fullscreen: Fullscreen::Stop }
    }
}

impl Settings {
    pub fn sound_volume(&self) -> Option<f32> {
        (!self.muted).then_some(self.volume)
    }

    pub fn layer_level(&self) -> LayerLevel {
        if self.fix_for_kde { LayerLevel::Bottom } else { LayerLevel::Background }
    }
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
        fps: v.get("fps").and_then(Value::as_f64).map(|x| (x as f32).clamp(1.0, 240.0)).unwrap_or(30.0),
        output: v.get("output").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        discrete_gpu: v.get("discrete_gpu").and_then(Value::as_bool).unwrap_or(false),
        wallpaper_engine: v.get("wallpaper_engine").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from),
        muted: v.get("muted").and_then(Value::as_bool).unwrap_or(true),
        volume: v.get("volume").and_then(Value::as_f64).map(|x| (x as f32).clamp(0.0, 1.0)).unwrap_or(0.5),
        auto_mute: v.get("auto_mute").and_then(Value::as_bool).unwrap_or(true),
        mute_fullscreen: v.get("mute_fullscreen").and_then(Value::as_bool).unwrap_or(true),
        fullscreen: match v.get("fullscreen").and_then(Value::as_str) {
            Some("play") => Fullscreen::Play,
            Some("pause") => Fullscreen::Pause,
            Some("stop") => Fullscreen::Stop,
            _ if v.get("pause_fullscreen") == Some(&Value::Bool(false)) => Fullscreen::Play,
            _ => Fullscreen::Stop,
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
    let Some(p) = wallpaper_props_file(dir) else {
        return HashMap::new();
    };
    let Ok(bytes) = std::fs::read(p) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return HashMap::new();
    };
    map.into_iter().collect()
}

pub fn mouse(props: &HashMap<String, Value>) -> bool {
    props.get("_mouse").and_then(Value::as_bool).unwrap_or(true)
}

pub fn scaling(props: &HashMap<String, Value>) -> (Scaling, bool) {
    let mode = match props.get("_scaling").and_then(Value::as_str) {
        Some("fit") => Scaling::Fit,
        Some("stretch") => Scaling::Stretch,
        _ => Scaling::Fill,
    };
    (mode, props.get("_bars").and_then(Value::as_str) == Some("edge"))
}

pub struct Item {
    pub id: String,
    pub kind: String,
    pub file: String,
    pub title: String,
    pub dir: PathBuf,
}

pub fn project_meta(dir: &Path) -> (String, String, String) {
    let proj: Value = std::fs::read(dir.join("project.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok())
        .unwrap_or(Value::Null);
    let s = |k: &str| proj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    (s("type").to_lowercase(), s("file"), s("title"))
}

impl Item {
    pub fn supported(&self) -> bool {
        match self.kind.as_str() {
            "scene" => {
                let f = crate::scene::scene_file(&self.dir);
                self.dir.join(&f).exists() || self.dir.join(Path::new(&f).with_extension("pkg")).exists()
            }
            "video" => !self.file.is_empty() && self.dir.join(&self.file).is_file() && crate::video::available(),
            "web" => !self.file.is_empty() && self.dir.join(&self.file).is_file() && crate::web::helper_path().is_some(),
            _ => false,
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
            .map(|i| json!({"id": i.id, "type": i.kind, "title": i.title, "supported": i.supported(), "path": i.dir}))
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
        match v.get("playing").and_then(Value::as_str) {
            Some(id) => println!("playing {id} on {} ({})  rss {} kB  private_dirty {} kB", v["output"], v["layer"], v["rss_kb"], v["private_dirty_kb"]),
            None => println!("idle ({})  rss {} kB  private_dirty {} kB", v["layer"], v["rss_kb"], v["private_dirty_kb"]),
        }
    }
    if v.get("error").is_some() {
        std::process::exit(1);
    }
    Ok(())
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
    let assets = assets();
    let mut eng = Engine::new(output, layer)?;
    eng.set_fps(fps);
    eng.set_sound(sound.sound_volume(), sound.auto_mute, sound.mute_fullscreen);
    eng.set_fullscreen(sound.fullscreen);
    if let Ok(id) = std::fs::read_to_string(state_file())
        && let Err(e) = resolve(id.trim()).and_then(|d| eng.load(&d, assets.as_deref())) {
            eprintln!("rust-lwpe: could not restore {}: {e}", id.trim());
        }
    let mut quit = false;
    while !quit {
        let Some(sleep) = eng.tick(fps)? else {
            eprintln!("rust-lwpe: compositor closed the surface");
            break;
        };
        while let Ok((s, _)) = listener.accept() {
            let reply = handle(&mut eng, s.try_clone()?, assets.as_deref(), output, fps, layer, &mut quit);
            let mut s = s;
            let _ = writeln!(s, "{reply}");
        }
        std::thread::sleep(sleep);
    }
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
    match (it.next(), it.next()) {
        (Some("play"), Some(arg)) => match resolve(arg).and_then(|d| eng.load(&d, assets)) {
            Ok(()) => {
                let f = state_file();
                let _ = std::fs::create_dir_all(f.parent().unwrap());
                let _ = std::fs::write(f, arg);
                json!({"ok": true, "playing": arg})
            }
            Err(e) => json!({"error": e.to_string()}),
        },
        (Some("stop"), None) => {
            eng.unload();
            let _ = std::fs::remove_file(state_file());
            json!({"ok": true})
        }
        (Some("status"), None) => json!({
            "playing": eng.current,
            "output": output,
            "fps": fps,
            "layer": layer.as_str(),
            "pid": std::process::id(),
            "rss_kb": mem_kb("VmRSS:", "status"),
            "private_dirty_kb": mem_kb("Private_Dirty:", "smaps_rollup"),
        }),
        (Some("quit"), None) => {
            *quit = true;
            json!({"ok": true})
        }
        _ => json!({"error": format!("unknown command: {}", line.trim())}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                "1704451349" => assert!(!it.supported(), "broken preset should remain unsupported"),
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
    fn settings_load_parses_fix_for_kde_and_clamps_fps() {
        let p = std::env::temp_dir().join("rust_lwpe_settings_test.json");
        std::fs::write(&p, r#"{"fix_for_kde":true,"fps":999,"output":"  DP-1  ","discrete_gpu":true,"wallpaper_engine":" /g/wallpaper_engine "}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert!(s.fix_for_kde);
        assert_eq!(s.layer_level(), LayerLevel::Bottom);
        assert_eq!(s.fps, 240.0);
        assert_eq!(s.output.as_deref(), Some("DP-1"));
        assert!(s.discrete_gpu);
        assert_eq!(s.wallpaper_engine, Some(PathBuf::from("/g/wallpaper_engine")));
    }

    #[test]
    fn sound_is_muted_by_default_and_volume_clamps() {
        assert_eq!(Settings::default().sound_volume(), None);
        let p = std::env::temp_dir().join("rust_lwpe_settings_sound_test.json");
        std::fs::write(&p, r#"{"muted":false,"volume":1.7,"auto_mute":false}"#).unwrap();
        let s = load_settings_from(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(s.sound_volume(), Some(1.0));
        assert!(!s.auto_mute);
        assert!(Settings::default().auto_mute);
    }

    #[test]
    fn fullscreen_stops_by_default_and_old_pause_off_means_play() {
        assert_eq!(Settings::default().fullscreen, Fullscreen::Stop);
        let p = std::env::temp_dir().join("rust_lwpe_settings_fullscreen_test.json");
        for (json, want) in [
            (r#"{"fullscreen":"play"}"#, Fullscreen::Play),
            (r#"{"fullscreen":"pause"}"#, Fullscreen::Pause),
            (r#"{"fullscreen":"stop"}"#, Fullscreen::Stop),
            (r#"{"pause_fullscreen":false}"#, Fullscreen::Play),
            (r#"{"pause_fullscreen":true}"#, Fullscreen::Stop),
            (r#"{"fullscreen":"pause","pause_fullscreen":false}"#, Fullscreen::Pause),
        ] {
            std::fs::write(&p, json).unwrap();
            assert_eq!(load_settings_from(&p).fullscreen, want, "{json}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn scaling_reads_wallpaper_keys_and_defaults_to_fill_black() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        assert_eq!(scaling(&HashMap::new()), (Scaling::Fill, false));
        assert_eq!(scaling(&props(json!({"_scaling": "fit", "_bars": "edge"}))), (Scaling::Fit, true));
        assert_eq!(scaling(&props(json!({"_scaling": "stretch"}))), (Scaling::Stretch, false));
        assert_eq!(scaling(&props(json!({"_scaling": "zoom", "_bars": 1}))), (Scaling::Fill, false));
    }

    #[test]
    fn mouse_is_on_unless_the_wallpaper_turns_it_off() {
        let props = |j: Value| j.as_object().unwrap().clone().into_iter().collect::<HashMap<_, _>>();
        assert!(mouse(&HashMap::new()));
        assert!(mouse(&props(json!({"_mouse": true}))));
        assert!(!mouse(&props(json!({"_mouse": false}))));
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
}
