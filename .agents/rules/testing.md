# Testing

- Run `cargo test` before every push. Builds compile shaders with `glslc`, so it must be installed.
- Test daemons and `run` get their own `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME`, so they never touch a real session. Keep `XDG_RUNTIME_DIR` short: Wayland socket paths are limited to 108 bytes.
- Never stop or replace the wallpaper running on the desktop, and never change the desktop's compositor config, to test.
- Play wallpapers in a headless compositor, not on the desktop: [skills/headless-check](../skills/headless-check/SKILL.md).
- Before merging a change to rendering, compare a branch build with a main build on the same wallpapers: same load errors, only the intended image changes, and memory per process (RSS plus the GPU's `drm-memory-*` from `/proc/<pid>/fdinfo`). Compare memory only on the same GPU.
