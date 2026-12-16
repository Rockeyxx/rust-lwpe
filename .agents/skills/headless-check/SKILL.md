---
name: headless-check
description: Play rust-lwpe wallpapers in a private headless sway session, never on the desktop, and compare a branch build with a main build (screenshots, load errors, memory). Use before merging any change to rendering, scenes, video or web wallpapers.
---

# Headless check

## 1. Start a private compositor

```sh
RT=/run/user/$(id -u)/lwpe-check          # short: socket paths are limited to 108 bytes
OUT=$PWD/target/check && mkdir -p "$RT" "$OUT"/{cfg,state,cache} && chmod 700 "$RT"
export XDG_RUNTIME_DIR=$RT XDG_CONFIG_HOME=$OUT/cfg XDG_STATE_HOME=$OUT/state XDG_CACHE_HOME=$OUT/cache
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WAYLAND_DISPLAY=wayland-1
unset DISPLAY HYPRLAND_INSTANCE_SIGNATURE
printf 'output HEADLESS-1 resolution 1920x1080\n' > "$OUT/sway.conf"
sway -c "$OUT/sway.conf" & 
```

Set `WLR_RENDER_DRM_DEVICE=/dev/dri/renderD12x` to pick the GPU. Every later command runs in this environment, so nothing reaches the real session.

## 2. Play and capture

- One wallpaper: `target/release/rust-lwpe run <id> --output HEADLESS-1`, then `grim shot.png` after it loads.
- A set, with memory: `tools/baseline.py --out <dir> --output HEADLESS-1 --engine "<binary> run {id} --output {output}" <ids>` records peak RSS, `Private_Dirty`, GPU time and a screenshot at 15 s.

The headless session has no input devices; test mouse and app clicks on a real desktop with the same private `XDG_*` dirs.

## 3. Compare with main

`tools/check.sh <out> <main-binary|ref-dir> <branch-binary> <ids>` does all of this in one call: it starts the private sway, runs `tools/baseline.py` on each build and prints `tools/compare.py`'s verdict. Set `WLR_RENDER_DRM_DEVICE` and `RUST_LWPE_GPU` to pick the GPUs.

- Builds run on a test clock (`RUST_LWPE_TEST_TIME`, 5 s) and hold that frame, so most scenes give the same pixels every run and compare exactly. Video, web and clock wallpapers keep moving; they are "live" and compare by a fuzzy threshold.
- Memory compares once the wallpaper has settled, not at the load peak, which swings by about 50 MB between runs of one build.
- Look only at what is flagged: each flagged item gets `<out>/crops/<id>.png` (Workshop preview, then old and new cropped to the changed area).
- Approved shots stand in for main: `tools/compare.py <ref-dir> <run-dir> --approve <ids>` copies a run's shots into the reference, and later checks pass `<ref-dir>` instead of a main binary. A wallpaper that changes on purpose gets approved once.
- Pass: nothing flagged, or only the intended changes, and no memory increase without a reason given in the PR.

## 4. Clean up

Stop `sway` and any `rust-lwpe` you started by PID, never by a `pkill -f` pattern that matches your own shell.
