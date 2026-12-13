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

1. Build main in a separate worktree and the branch in its own.
2. Run `tools/baseline.py` once per build on the same ids and GPU.
3. `tools/compare.py <main-dir> <branch-dir>` lists the wallpapers whose screenshot changed and makes a contact sheet.
4. Pass: the same load errors, only intended image changes, and no memory increase without a reason given in the PR.

## 4. Clean up

Stop `sway` and any `rust-lwpe` you started by PID, never by a `pkill -f` pattern that matches your own shell.
