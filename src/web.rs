//! Optional external `rust-lwpe-web` helper launcher for `type = "web"` wallpapers.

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

pub fn build_args(html: &Path, output: Option<&str>, layer: LayerLevel, props: Option<&Path>) -> Vec<String> {
    let mut args = vec!["--layer".to_string(), layer.as_str().to_string()];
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

pub fn spawn(html: &Path, output: Option<&str>, layer: LayerLevel, props: Option<&Path>) -> R<Child> {
    let bin = helper_path().ok_or("rust-lwpe-web helper not built or found in PATH")?;
    crate::sound::die_with_parent(Command::new(bin).args(build_args(html, output, layer, props)).stdin(Stdio::piped()))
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
        let a = build_args(Path::new("/tmp/index.html"), Some("DP-1"), LayerLevel::Bottom, Some(Path::new("/tmp/p.json")));
        assert_eq!(a, vec!["--layer", "bottom", "--output", "DP-1", "--props", "/tmp/p.json", "/tmp/index.html"]);
    }
}
