//! Optional external `rust-lwpe-web` helper launcher for `type = "web"` wallpapers.

use crate::render::Grade;
use crate::vk::R;
use crate::wl::{LayerLevel, MAX_WINDOW_SIZE, MIN_WINDOW_SIZE, clamp_window_size};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub fn helper_path() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join("rust-lwpe-web");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("rust-lwpe-web");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    option_env!("LWPE_WEB_HELPER")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

pub fn volume_js(v: f32) -> String {
    format!(
        r#"(function(V){{
var d=Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype,"volume");
Object.defineProperty(HTMLMediaElement.prototype,"volume",{{configurable:true,get:function(){{return this.__lwpeV===undefined?1:this.__lwpeV}},set:function(x){{if(!(x>=0&&x<=1))return d.set.call(this,x);d.set.call(this,x*V);this.__lwpeV=x}}}});
var fix=function(m){{if(m.__lwpeV===undefined)m.volume=1}};
var play=HTMLMediaElement.prototype.play;
HTMLMediaElement.prototype.play=function(){{fix(this);return play.apply(this,arguments)}};
document.addEventListener("play",function(e){{if(e.target instanceof HTMLMediaElement)fix(e.target)}},true);
var A=window.AudioContext||window.webkitAudioContext,B=window.BaseAudioContext||A,dd=B&&Object.getOwnPropertyDescriptor(B.prototype,"destination");
if(dd)Object.defineProperty(B.prototype,"destination",{{configurable:true,get:function(){{var r=dd.get.call(this);if(!(this instanceof A))return r;if(!this.__lwpeG){{var g=this.createGain();g.gain.value=V;g.connect(r);g.maxChannelCount=r.maxChannelCount;this.__lwpeG=g}}return this.__lwpeG}}}});
}})({v});"#
    )
}

pub fn grade_js(g: &Grade) -> Option<String> {
    let mut css = String::new();
    if let Some([b, c, s, h]) = g.color {
        css += &format!("filter:contrast({c}) brightness({b}) saturate({s}) hue-rotate({}deg);", h * 360.0);
    }
    if g.flip {
        css += "transform:scaleX(-1);min-height:100vh;";
    }
    (!css.is_empty()).then(|| {
        format!(r#"(function(){{var s=document.createElement("style");s.textContent="html{{{css}}}";var add=function(){{(document.head||document.documentElement).appendChild(s)}};if(document.documentElement)add();else document.addEventListener("DOMContentLoaded",add);}})();"#)
    })
}

/// Wallpaper Engine's File type extensions for directory properties.
pub const IMAGE_EXTS: &str = "png,apng,jpg,jpeg,bmp,gif,svg,webp";

/// A `directory` user property whose folder is set: the helper scans and watches it.
#[derive(Debug, PartialEq)]
pub struct DirProp {
    pub key: String,
    pub path: PathBuf,
    pub exts: &'static str,
    pub fetchall: bool,
}

pub fn dir_props(content: &Path, overrides: &HashMap<String, Value>) -> Vec<DirProp> {
    let proj = crate::ctl::read_project(content);
    let Some(props) = proj["general"]["properties"].as_object() else { return vec![] };
    props
        .iter()
        .filter(|(_, p)| p["type"] == "directory")
        .filter_map(|(k, p)| {
            let path = PathBuf::from(overrides.get(k)?.as_str()?);
            path.is_dir().then(|| DirProp { key: k.clone(), path, exts: if p["fileType"] == "video" { "webm,ogv" } else { IMAGE_EXTS }, fetchall: p["mode"] == "fetchall" })
        })
        .collect()
}

/// Page side of directory properties: keeps each folder's files, forwards `fetchall` batches
/// URL-encoded like WE, and answers `wallpaperRequestRandomFileForProperty` from a shuffled bag.
pub fn dirs_js(dirs: &[DirProp]) -> String {
    let fetchall: serde_json::Map<String, Value> = dirs.iter().map(|d| (d.key.clone(), Value::from(d.fetchall))).collect();
    format!(
        r#"(function(F){{
var L={{}},S={{}},R={{}},Q={{}},B={{}},last={{}};
function rel(p){{return p.replace(/^\/+/,"")}}
function fwd(fn,k,a){{var l=window.wallpaperPropertyListener;if(!F[k]||!l||!l[fn])return;var e=a.map(function(p){{return rel(p).split("/").map(encodeURIComponent).join("/")}});for(var i=0;i<e.length;i+=200)try{{l[fn](k,e.slice(i,i+200))}}catch(x){{}}}}
function pick(k){{var l=L[k]||[];if(!l.length)return "";if(!B[k]||!B[k].length){{var b=l.slice(),t;for(var i=b.length-1;i>0;i--){{var j=Math.floor(Math.random()*(i+1));t=b[i];b[i]=b[j];b[j]=t}}if(b.length>1&&b[b.length-1]===last[k]){{t=b[0];b[0]=b[b.length-1];b[b.length-1]=t}}B[k]=b}}return rel(last[k]=B[k].pop())}}
window.__lwpeDir=function(op,k,a){{var l=L[k]||(L[k]=[]),s=S[k]||(S[k]={{}});
if(op==="add"){{a.forEach(function(p){{if(!s[p]){{s[p]=1;l.push(p)}}}});B[k]=null;fwd("userDirectoryFilesAddedOrChanged",k,a)}}
else if(op==="remove"){{var gone=l.filter(function(p){{return a.some(function(r){{return p===r||p.indexOf(r+"/")===0}})}});gone.forEach(function(p){{delete s[p]}});L[k]=l.filter(function(p){{return s[p]}});B[k]=null;if(gone.length)fwd("userDirectoryFilesRemoved",k,gone)}}
else if(op==="ready"){{R[k]=1;(Q[k]||[]).forEach(function(c){{c(k,pick(k))}});Q[k]=[]}}}};
window.wallpaperRequestRandomFileForProperty=function(k,cb){{if(!R[k]){{(Q[k]=Q[k]||[]).push(cb);return}}setTimeout(function(){{cb(k,pick(k))}},0)}};
}})({});"#,
        Value::Object(fetchall)
    )
}

fn build_args_with(mut args: Vec<String>, output: Option<&str>, html: &Path, props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp]) -> Vec<String> {
    let dir_js = (!dirs.is_empty()).then(|| dirs_js(dirs));
    let script = (volume < 1.0).then(|| volume_js(volume)).into_iter().chain(grade_js(grade)).chain(dir_js).collect::<String>();
    if !script.is_empty() {
        args.push("--script".to_string());
        args.push(script);
    }
    if let Some(out) = output {
        args.push("--output".to_string());
        args.push(out.to_string());
    }
    if let Some(p) = props {
        args.push("--props".to_string());
        args.push(p.to_string_lossy().into_owned());
    }
    for d in dirs {
        args.extend(["--dir".to_string(), d.key.clone(), d.path.to_string_lossy().into_owned(), d.exts.to_string()]);
    }
    args.push(html.to_string_lossy().into_owned());
    args
}

/// Resolve and contain a web wallpaper's main HTML file inside its wallpaper content directory.
pub fn resolve_web_html(dir: &Path) -> R<PathBuf> {
    use std::path::Component;
    let (_, file, _) = crate::ctl::project_meta(dir);
    if file.is_empty() {
        return Err("web file missing: project.json has empty file".into());
    }
    let rel = Path::new(&file);
    if rel.is_absolute()
        || rel.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(format!("web file escapes wallpaper directory: {file}").into());
    }
    let content = crate::ctl::content_dir(dir);
    let canon_content = content
        .canonicalize()
        .map_err(|e| format!("wallpaper directory missing ({}): {e}", content.display()))?;
    let path = content.join(rel);
    let canon_path = path
        .canonicalize()
        .map_err(|e| format!("web file missing ({}): {e}", path.display()))?;
    if !canon_path.starts_with(&canon_content) {
        return Err(format!("web file escapes wallpaper directory: {file}").into());
    }
    if !canon_path.is_file() {
        return Err(format!("web file missing: {}", canon_path.display()).into());
    }
    Ok(canon_path)
}

fn layer_args(layer: LayerLevel) -> Vec<String> {
    // Emit "bottom" for Above so older standalone rust-lwpe-web binaries stay on the bottom layer
    // instead of silently ignoring "above" and falling back to background.
    let name = if layer == LayerLevel::Background { "background" } else { "bottom" };
    vec!["--layer".to_string(), name.to_string()]
}

pub fn build_args(html: &Path, output: Option<&str>, layer: LayerLevel, props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp]) -> Vec<String> {
    build_args_with(layer_args(layer), output, html, props, volume, grade, dirs)
}

/// The farthest left or top edge of a region, as in the helper.
const MAX_RECT_POS: u32 = 32768;

fn valid_rect([x, y, w, h]: [u32; 4]) -> bool {
    x <= MAX_RECT_POS && y <= MAX_RECT_POS && (1..=MAX_WINDOW_SIZE).contains(&w) && (1..=MAX_WINDOW_SIZE).contains(&h)
}

/// `rect` if the helper takes it, else why not.
pub fn check_rect(rect: [u32; 4]) -> Result<[u32; 4], String> {
    valid_rect(rect)
        .then_some(rect)
        .ok_or_else(|| format!("invalid web region {rect:?} (x and y must be 0..={MAX_RECT_POS}, width and height 1..={MAX_WINDOW_SIZE})"))
}

/// `rect` is `[x, y, w, h]` inside `output` in output-local logical pixels
/// (see `screens::web_split_rect`).
#[allow(clippy::too_many_arguments)]
pub fn build_rect_args(html: &Path, output: Option<&str>, layer: LayerLevel, rect: [u32; 4], props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp]) -> Vec<String> {
    let [x, y, w, h] = rect;
    let mut mode = layer_args(layer);
    mode.extend(["--rect".to_string(), format!("{x},{y},{w}x{h}")]);
    build_args_with(mode, output, html, props, volume, grade, dirs)
}

pub fn build_window_args(html: &Path, size: (u32, u32), props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp]) -> Vec<String> {
    let (w, h) = clamp_window_size(size.0, size.1);
    let mode = vec!["--window".to_string(), format!("{w}x{h}")];
    build_args_with(mode, None, html, props, volume, grade, dirs)
}

/// Send the helper's sound to `device`. WebKit picks the GStreamer sink itself, so set both variables:
/// libpulse (`pulsesink`) reads `PULSE_SINK`, libpipewire (`pipewiresink`) reads `PIPEWIRE_NODE`.
pub fn apply_output_device(cmd: &mut Command, device: Option<&str>) {
    if let Some(sink) = device.and_then(crate::sound::parse_output_device) {
        cmd.env("PULSE_SINK", &sink).env("PIPEWIRE_NODE", &sink);
    }
}

fn spawn_with_args(args: Vec<String>, audio_output_device: Option<&str>) -> R<Child> {
    let bin = helper_path().ok_or("rust-lwpe-web helper not built or found in PATH")?;
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::piped());
    apply_output_device(&mut cmd, audio_output_device);
    crate::sound::die_with_parent(&mut cmd)
        .spawn()
        .map_err(|e| format!("web helper spawn: {e}").into())
}

pub fn spawn(html: &Path, output: Option<&str>, layer: LayerLevel, props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp], audio_output_device: Option<&str>) -> R<Child> {
    spawn_with_args(build_args(html, output, layer, props, volume, grade, dirs), audio_output_device)
}

/// Play a page in one region, or a rectangle of regions, of a split screen (output-local logical pixels).
#[allow(clippy::too_many_arguments)]
pub fn spawn_rect(html: &Path, output: Option<&str>, layer: LayerLevel, rect: [u32; 4], props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp], audio_output_device: Option<&str>) -> R<Child> {
    let rect = check_rect(rect)?;
    spawn_with_args(build_rect_args(html, output, layer, rect, props, volume, grade, dirs), audio_output_device)
}

pub fn spawn_window(html: &Path, size: (u32, u32), props: Option<&Path>, volume: f32, grade: &Grade, dirs: &[DirProp], audio_output_device: Option<&str>) -> R<Child> {
    let (w, h) = size;
    if !(MIN_WINDOW_SIZE..=MAX_WINDOW_SIZE).contains(&w) || !(MIN_WINDOW_SIZE..=MAX_WINDOW_SIZE).contains(&h) {
        return Err(format!("invalid window size {w}x{h} (each side must be {MIN_WINDOW_SIZE}..={MAX_WINDOW_SIZE})").into());
    }
    spawn_with_args(build_window_args(html, size, props, volume, grade, dirs), audio_output_device)
}

pub fn set_muted(child: &mut Child, muted: bool) {
    if let Some(input) = child.stdin.as_mut() {
        let _ = input.write_all(if muted { b"1" } else { b"0" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn web_helper_is_found_when_webkit_installed() {
        if Command::new("pkg-config").args(["--exists", "webkit2gtk-4.1", "gtk-layer-shell-0"]).status().is_ok_and(|s| s.success()) {
            assert!(helper_path().is_some(), "expected rust-lwpe-web helper to be compiled and locatable");
        }
    }

    #[test]
    fn mute_changes_reach_the_helper_through_stdin() {
        let mut child = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        set_muted(&mut child, true);
        set_muted(&mut child, false);
        drop(child.stdin.take());
        assert_eq!(child.wait_with_output().unwrap().stdout, b"10");
    }

    #[test]
    fn directory_properties_with_a_folder_set_become_helper_dirs() {
        let ws = std::env::temp_dir().join("rust_lwpe_web_dirs");
        std::fs::create_dir_all(ws.join("pics")).unwrap();
        std::fs::write(ws.join("project.json"), r#"{"general":{"properties":{
            "all":{"type":"directory","mode":"fetchall"},
            "clips":{"type":"directory","fileType":"video"},
            "unset":{"type":"directory"},
            "file":{"type":"file"}}}}"#).unwrap();
        let pics = ws.join("pics").to_string_lossy().into_owned();
        let ov = HashMap::from([("all".to_string(), json!(pics)), ("clips".to_string(), json!(pics)), ("file".to_string(), json!(pics)), ("unset".to_string(), json!(""))]);
        let mut d = dir_props(&ws, &ov);
        d.sort_by(|a, b| a.key.cmp(&b.key));
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].key.as_str(), d[0].fetchall, d[0].exts), ("all", true, IMAGE_EXTS));
        assert_eq!((d[1].key.as_str(), d[1].fetchall, d[1].exts), ("clips", false, "webm,ogv"));
        let a = build_args(Path::new("/w/i.html"), None, LayerLevel::Bottom, None, 1.0, &Grade::default(), &d);
        assert!(a.windows(4).any(|w| w == ["--dir", "all", pics.as_str(), IMAGE_EXTS]));
        let script = &a[a.iter().position(|x| x == "--script").unwrap() + 1];
        assert!(script.contains(r#"{"all":true,"clips":false}"#) || script.contains(r#"{"clips":false,"all":true}"#));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn page_gets_folder_files_like_wallpaper_engine() {
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let setup = r#"var window = globalThis, log = [];
                globalThis.setTimeout = function (f) { f(); };
                window.wallpaperPropertyListener = {
                    userDirectoryFilesAddedOrChanged: function (k, a) { log.push('add ' + k + ' ' + a.length + ' ' + a[0]); },
                    userDirectoryFilesRemoved: function (k, a) { log.push('rm ' + k + ' ' + a.join('|')); } };"#;
            ctx.eval::<(), _>(setup).unwrap();
            ctx.eval::<(), _>(dirs_js(&[DirProp { key: "all".into(), path: "/p".into(), exts: IMAGE_EXTS, fetchall: true }, DirProp { key: "one".into(), path: "/q".into(), exts: IMAGE_EXTS, fetchall: false }])).unwrap();
            let run = |js: &str| ctx.eval::<String, _>(js).unwrap();
            // fetchall: batches of 200, URL-encoded, no leading slash; removing a folder removes the files under it
            run("var big = []; for (var i = 0; i < 450; i++) big.push('/home/a b/' + i + '.png'); __lwpeDir('add', 'all', big); __lwpeDir('add', 'all', ['/x/sub/1.png', '/x/subway.png']); __lwpeDir('remove', 'all', ['/x/sub']); ''");
            assert_eq!(run("log.join('\\n')"), "add all 200 home/a%20b/0.png\nadd all 200 home/a%20b/200.png\nadd all 50 home/a%20b/400.png\nadd all 2 x/sub/1.png\nrm all x/sub/1.png");
            // ondemand: requests wait for the scan, never forward events, shuffle without immediate repeats, plain paths
            run("var got = []; wallpaperRequestRandomFileForProperty('one', function (k, p) { got.push(p); }); ''");
            assert_eq!(run("got.length + ''"), "0");
            run("log = []; __lwpeDir('add', 'one', ['/q/a#1.png', '/q/b.png', '/q/c.png']); __lwpeDir('ready', 'one', []); ''");
            assert_eq!(run("log.length + ' ' + got.length + ' ' + /^q\\/[abc]/.test(got[0])"), "0 1 true");
            run("for (var i = 0; i < 30; i++) wallpaperRequestRandomFileForProperty('one', function (k, p) { got.push(p); }); ''");
            assert_eq!(run("var ok = true; for (var i = 1; i < got.length; i++) ok = ok && got[i] !== got[i - 1]; var s = {}; got.slice(0, 3).forEach(function (p) { s[p] = 1; }); ok + ' ' + Object.keys(s).length + ' ' + (got.indexOf('q/a#1.png') >= 0)"), "true 3 true");
            assert_eq!(run("var e = []; wallpaperRequestRandomFileForProperty('none', function (k, p) { e.push(k + '=' + p); }); __lwpeDir('ready', 'none', []); e.join()"), "none=");
        });
    }

    #[test]
    fn build_args_includes_layer_and_output() {
        let none = Grade::default();
        let a = build_args(Path::new("/tmp/index.html"), Some("DP-1"), LayerLevel::Bottom, Some(Path::new("/tmp/p.json")), 1.0, &none, &[]);
        assert_eq!(a, vec!["--layer", "bottom", "--output", "DP-1", "--props", "/tmp/p.json", "/tmp/index.html"]);
        let a = build_args(Path::new("/tmp/index.html"), None, LayerLevel::Bottom, None, 0.5, &none, &[]);
        assert_eq!(a[..3], ["--layer", "bottom", "--script"]);
        assert_eq!(a[3], volume_js(0.5));
        let flip = Grade { flip: true, ..Grade::default() };
        let a = build_args(Path::new("/tmp/index.html"), None, LayerLevel::Bottom, None, 0.5, &flip, &[]);
        assert_eq!(a[3], volume_js(0.5) + &grade_js(&flip).unwrap());
        for (level, expected) in [
            (LayerLevel::Background, "background"),
            (LayerLevel::Bottom, "bottom"),
            (LayerLevel::Above, "bottom"),
        ] {
            let a = build_args(Path::new("/tmp/index.html"), None, level, None, 1.0, &none, &[]);
            assert_eq!(a, ["--layer", expected, "/tmp/index.html"]);
        }
    }

    #[test]
    fn build_rect_args_places_the_page_in_a_cell_of_the_output() {
        let none = Grade::default();
        let html = Path::new("/tmp/index.html");
        let a = build_rect_args(html, Some("DP-1"), LayerLevel::Above, [960, 0, 960, 1080], None, 1.0, &none, &[]);
        assert_eq!(a, ["--layer", "bottom", "--rect", "960,0,960x1080", "--output", "DP-1", "/tmp/index.html"]);

        let flip = Grade { flip: true, ..Grade::default() };
        let dirs = [DirProp { key: "all".into(), path: PathBuf::from("/pics"), exts: IMAGE_EXTS, fetchall: true }];
        let a = build_rect_args(html, Some("HDMI-A-1"), LayerLevel::Background, [0, 540, 33, 1], Some(Path::new("/tmp/p.json")), 0.5, &flip, &dirs);
        let script = volume_js(0.5) + &grade_js(&flip).unwrap() + &dirs_js(&dirs);
        assert_eq!(
            a,
            [
                "--layer", "background", "--rect", "0,540,33x1", "--script", script.as_str(), "--output", "HDMI-A-1",
                "--props", "/tmp/p.json", "--dir", "all", "/pics", IMAGE_EXTS, "/tmp/index.html",
            ]
        );
    }

    #[test]
    fn rects_are_bounded_like_the_helper() {
        for ok in [[0, 0, 1, 1], [32768, 32768, MAX_WINDOW_SIZE, MAX_WINDOW_SIZE], [1280, 720, 1280, 720]] {
            assert!(valid_rect(ok), "{ok:?}");
        }
        let bad = [
            [0, 0, 0, 1],
            [0, 0, 1, 0],
            [0, 0, MAX_WINDOW_SIZE + 1, 1],
            [0, 0, 1, MAX_WINDOW_SIZE + 1],
            [32769, 0, 1, 1],
            [0, 32769, 1, 1],
            [u32::MAX; 4],
        ];
        for rect in bad {
            assert!(!valid_rect(rect), "{rect:?}");
            let err = spawn_rect(Path::new("/tmp/index.html"), Some("DP-1"), LayerLevel::Above, rect, None, 1.0, &Grade::default(), &[], None).unwrap_err();
            assert!(err.to_string().contains("invalid web region"), "{rect:?}: {err}");
        }
    }

    /// The helper checks its arguments before it opens a display. The display named here does not
    /// exist, so a rect accepted by mistake fails instead of showing on the desktop.
    #[test]
    fn helper_rejects_bad_rects() {
        let Some(bin) = option_env!("LWPE_WEB_HELPER").filter(|s| !s.is_empty()) else { return };
        let run = |args: &[&str]| {
            let out = Command::new(bin).args(args).env("WAYLAND_DISPLAY", "lwpe-none").output().unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        // A good rect without a page: usage error, but no complaint about the rect.
        for good in ["0,0,1x1", "32768,32768,8192x8192", "960,0,960x1080"] {
            let (code, err) = run(&["--rect", good]);
            assert!(code == Some(2) && !err.contains("--rect"), "{good}: {code:?} {err}");
        }
        let bad = [
            "", "0,0,0x1", "0,0,1x0", "0,0,8193x1", "0,0,1x8193", "32769,0,1x1", "0,32769,1x1", "-1,0,1x1", "+1,0,1x1", " 0,0,1x1", "0,0,1x1 ",
            "0,0,1x1x", "0,0,1x1,", "0,0,1", "0,0,1x", "0,0", "0x0,1x1", "0,0,1,1", "0,0,1X1", "a,0,1x1", "4294967296,0,1x1", "0,0,4294967297x1",
            "99999999999999999999,0,1x1",
        ];
        for rect in bad {
            let (code, err) = run(&["--rect", rect, "/tmp/index.html"]);
            assert!(code == Some(2) && err.contains("invalid --rect"), "{rect:?}: {code:?} {err}");
        }
        let (code, err) = run(&["/tmp/index.html", "--rect"]);
        assert!(code == Some(2) && err.contains("--rect requires"), "{code:?} {err}");
        for args in [["--rect", "0,0,64x64", "--window", "64x64", "/tmp/index.html"], ["--window", "64x64", "--rect", "0,0,64x64", "/tmp/index.html"]] {
            let (code, err) = run(&args);
            assert!(code == Some(2) && err.contains("cannot be combined"), "{code:?} {err}");
        }
        // Regression checks for parse_int reuse in --window and --layer above alias.
        for bad_win in ["63x64", "64x63", "8193x64", "64x8193"] {
            let (code, err) = run(&["--window", bad_win, "/tmp/index.html"]);
            assert!(code == Some(2) && err.contains("invalid --window"), "{bad_win}: {code:?} {err}");
        }
        for good_win in ["64x64", "64X64"] {
            let (code, err) = run(&["--window", good_win]);
            assert!(code == Some(2) && !err.contains("--window"), "{good_win}: {code:?} {err}");
        }
        for level in ["background", "bottom", "above"] {
            let (code, err) = run(&["--layer", level]);
            assert!(code == Some(2) && err.is_empty(), "{level}: {code:?} {err}");
        }
    }

    #[test]
    fn resolve_web_html_rejects_traversal_and_resolves_inside_dir() {
        let root = std::env::temp_dir().join(format!("rust_lwpe_web_resolve_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let wp = root.join("wp");
        std::fs::create_dir_all(&wp).unwrap();
        std::fs::write(wp.join("index.html"), "<h1>ok</h1>").unwrap();
        std::fs::write(root.join("escape.html"), "<h1>no</h1>").unwrap();

        std::fs::write(wp.join("project.json"), r#"{"type":"web","file":"index.html"}"#).unwrap();
        assert_eq!(resolve_web_html(&wp).unwrap(), wp.join("index.html").canonicalize().unwrap());

        std::fs::write(wp.join("project.json"), r#"{"type":"web","file":"../escape.html"}"#).unwrap();
        assert!(resolve_web_html(&wp).is_err());

        std::fs::write(wp.join("project.json"), r#"{"type":"web","file":"/etc/hosts"}"#).unwrap();
        assert!(resolve_web_html(&wp).is_err());

        std::fs::write(wp.join("project.json"), r#"{"type":"web","file":""}"#).unwrap();
        assert!(resolve_web_html(&wp).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("escape.html"), wp.join("link.html")).unwrap();
            std::fs::write(wp.join("project.json"), r#"{"type":"web","file":"link.html"}"#).unwrap();
            assert!(resolve_web_html(&wp).is_err());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_window_args_includes_window_and_omits_layer_and_output() {
        let none = Grade::default();
        let a = build_window_args(Path::new("/tmp/index.html"), (1280, 720), Some(Path::new("/tmp/p.json")), 1.0, &none, &[]);
        assert_eq!(a, vec!["--window", "1280x720", "--props", "/tmp/p.json", "/tmp/index.html"]);
        assert!(!a.iter().any(|x| x == "--layer" || x == "--output"));

        let clamped = build_window_args(Path::new("/tmp/index.html"), (10, 20000), None, 1.0, &none, &[]);
        assert_eq!(clamped, vec!["--window", "64x8192", "/tmp/index.html"]);

        let flip = Grade { flip: true, ..Grade::default() };
        let dirs = [DirProp { key: "all".into(), path: PathBuf::from("/pics"), exts: IMAGE_EXTS, fetchall: true }];
        let a = build_window_args(Path::new("/tmp/index.html"), (800, 600), Some(Path::new("/tmp/p.json")), 0.5, &flip, &dirs);
        assert_eq!(a[..3], ["--window", "800x600", "--script"]);
        assert_eq!(a[3], volume_js(0.5) + &grade_js(&flip).unwrap() + &dirs_js(&dirs));
        assert!(!a.iter().any(|x| x == "--layer" || x == "--output"));
        assert!(a.windows(2).any(|w| w == ["--props", "/tmp/p.json"]));
        assert!(a.windows(4).any(|w| w == ["--dir", "all", "/pics", IMAGE_EXTS]));
        assert_eq!(a.last().map(String::as_str), Some("/tmp/index.html"));
    }

    #[test]
    fn spawn_window_rejects_out_of_bounds_sizes() {
        let none = Grade::default();
        assert!(spawn_window(Path::new("/tmp/index.html"), (63, 720), None, 1.0, &none, &[], None).is_err());
        assert!(spawn_window(Path::new("/tmp/index.html"), (1280, 8193), None, 1.0, &none, &[], None).is_err());
    }

    #[test]
    fn grade_css_flips_and_colours_the_page() {
        assert_eq!(grade_js(&Grade { lut: Some(("/x.tex".into(), 1.0)), ..Grade::default() }), None);
        let css = |g: Grade| grade_js(&g).unwrap();
        assert!(css(Grade { flip: true, ..Grade::default() }).contains("transform:scaleX(-1);min-height:100vh;"));
        let c = css(Grade { color: Some([1.5, 0.5, 0.0, 0.25]), ..Grade::default() });
        assert!(c.contains("filter:contrast(0.5) brightness(1.5) saturate(0) hue-rotate(90deg)"), "{c}");
        assert!(!c.contains("transform"));
    }

    #[test]
    fn volume_script_scales_media_elements_and_web_audio() {
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            c.eval::<(), _>(
                r#"var window = globalThis, listeners = {};
                var document = { addEventListener: function(t, f) { listeners[t] = f; } };
                function HTMLMediaElement() {}
                Object.defineProperty(HTMLMediaElement.prototype, "volume", { configurable: true, get: function() { return this.real === undefined ? 1 : this.real; }, set: function(x) { if (x < 0 || x > 1) throw new RangeError(); this.real = x; } });
                HTMLMediaElement.prototype.play = function() { return "played"; };
                function BaseAudioContext() {}
                Object.defineProperty(BaseAudioContext.prototype, "destination", { configurable: true, get: function() { return this.dest || (this.dest = { maxChannelCount: 6 }); } });
                BaseAudioContext.prototype.createGain = function() { return { gain: { value: 1 }, connect: function(d) { this.to = d; } }; };
                function AudioContext() {}
                AudioContext.prototype = Object.create(BaseAudioContext.prototype);"#,
            )
            .unwrap();
            c.eval::<(), _>(volume_js(0.5)).unwrap();
            let check = |js: &str| assert!(c.eval::<bool, _>(js).unwrap(), "{js}");
            check("var m = new HTMLMediaElement(); m.play() === 'played' && m.real === 0.5 && m.volume === 1");
            check("m.volume = 0.4; m.real === 0.2 && m.volume === 0.4");
            check("try { m.volume = 2; false } catch (e) { e instanceof RangeError }");
            check("var t = new HTMLMediaElement(); listeners.play({ target: t }); t.real === 0.5");
            check("var a = new AudioContext(), g = a.destination; g === a.destination && g.gain.value === 0.5 && g.to === a.dest && g.maxChannelCount === 6");
            check("var o = new BaseAudioContext(); o.destination === o.dest");
        });
    }

    #[test]
    fn output_device_sets_both_sink_variables_only_for_valid_non_default_sinks() {
        let sink_env = |device: Option<&str>| {
            let mut cmd = Command::new("true");
            apply_output_device(&mut cmd, device);
            let mut envs = cmd
                .get_envs()
                .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned())))
                .collect::<Vec<_>>();
            envs.sort();
            envs
        };
        for device in [None, Some(""), Some("  "), Some("default"), Some("Default"), Some("--device=evil"), Some("-d"), Some("bad\nsink"), Some("bad sink")] {
            assert_eq!(sink_env(device), vec![], "{device:?}");
        }
        for device in ["alsa_output.test", "  alsa_output.test  "] {
            let want = Some("alsa_output.test".to_string());
            assert_eq!(sink_env(Some(device)), vec![("PIPEWIRE_NODE".to_string(), want.clone()), ("PULSE_SINK".to_string(), want)]);
        }
    }
}
