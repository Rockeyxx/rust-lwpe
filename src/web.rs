//! Optional external `rust-lwpe-web` helper launcher for `type = "web"` wallpapers.

use crate::render::Grade;
use crate::vk::R;
use crate::wl::LayerLevel;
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

pub fn build_args(html: &Path, output: Option<&str>, layer: LayerLevel, props: Option<&Path>, volume: f32, grade: &Grade) -> Vec<String> {
    let mut args = vec!["--layer".to_string(), layer.as_str().to_string()];
    let script = (volume < 1.0).then(|| volume_js(volume)).into_iter().chain(grade_js(grade)).collect::<String>();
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
    args.push(html.to_string_lossy().into_owned());
    args
}

pub fn spawn(html: &Path, output: Option<&str>, layer: LayerLevel, props: Option<&Path>, volume: f32, grade: &Grade) -> R<Child> {
    let bin = helper_path().ok_or("rust-lwpe-web helper not built or found in PATH")?;
    crate::sound::die_with_parent(Command::new(bin).args(build_args(html, output, layer, props, volume, grade)).stdin(Stdio::piped()))
        .spawn()
        .map_err(|e| format!("web helper spawn: {e}").into())
}

pub fn set_muted(child: &mut Child, muted: bool) {
    if let Some(input) = child.stdin.as_mut() {
        let _ = input.write_all(if muted { b"1" } else { b"0" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn build_args_includes_layer_and_output() {
        let none = Grade::default();
        let a = build_args(Path::new("/tmp/index.html"), Some("DP-1"), LayerLevel::Bottom, Some(Path::new("/tmp/p.json")), 1.0, &none);
        assert_eq!(a, vec!["--layer", "bottom", "--output", "DP-1", "--props", "/tmp/p.json", "/tmp/index.html"]);
        let a = build_args(Path::new("/tmp/index.html"), None, LayerLevel::Bottom, None, 0.5, &none);
        assert_eq!(a[..3], ["--layer", "bottom", "--script"]);
        assert_eq!(a[3], volume_js(0.5));
        let flip = Grade { flip: true, ..Grade::default() };
        let a = build_args(Path::new("/tmp/index.html"), None, LayerLevel::Bottom, None, 0.5, &flip);
        assert_eq!(a[3], volume_js(0.5) + &grade_js(&flip).unwrap());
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
}
