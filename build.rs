// Compiles shaders/*.{vert,frag} to SPIR-V with glslc (from shaderc) and,
// if WebKitGTK + gtk-layer-shell are present, builds the standalone optional `rust-lwpe-web` helper.
use std::process::Command;

fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    for name in ["quad.vert", "quad.frag", "refract.vert", "refract.frag", "video.vert", "video.frag", "bloom.frag", "shadow.vert", "shadow_skinned.vert", "shadow_image.vert", "shadow_image.frag", "transition.frag"] {
        println!("cargo:rerun-if-changed=shaders/{name}");
        let status = Command::new("glslc")
            .args(["-O", "--target-env=vulkan1.3", &format!("shaders/{name}"), "-o", &format!("{out}/{name}.spv")])
            .status()
            .expect("glslc not found: install shaderc");
        assert!(status.success(), "glslc failed on {name}");
    }

    println!("cargo:rerun-if-changed=contrib/rust-lwpe-web.c");
    let helper = compile_web_helper(&out).unwrap_or_default();
    println!("cargo:rustc-env=LWPE_WEB_HELPER={helper}");
}

fn compile_web_helper(out: &str) -> Option<String> {
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "webkit2gtk-4.1", "gtk-layer-shell-0"])
        .output()
        .ok()?;
    if !flags.status.success() {
        return None;
    }
    let dst = format!("{out}/rust-lwpe-web");
    let mut cmd = Command::new("gcc");
    cmd.args(["-O2", "contrib/rust-lwpe-web.c", "-o", &dst]);
    cmd.args(String::from_utf8_lossy(&flags.stdout).split_whitespace());
    if cmd.status().ok()?.success() { Some(dst) } else { None }
}
