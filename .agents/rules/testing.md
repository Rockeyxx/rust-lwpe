# Testing

- Run `cargo test` before every push. Builds compile shaders with `glslc`, so it must be installed. When sharing `CARGO_TARGET_DIR` across git worktrees, `touch src/main.rs gui/src/main.rs` before building or testing so Cargo does not reuse a binary from another checkout.
- Any new user setting must be wired through every entry point (`src/ctl.rs` daemon, `src/main.rs` standalone `run`, and `gui/src/model.rs` / `gui/src/main.rs`) in the same PR, with round-trip tests.
- Test daemons and `run` get their own `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME`, so they never touch a real session (including `$XDG_DATA_HOME/applications/rust-lwpe.desktop` written for global hotkeys). Keep `XDG_RUNTIME_DIR` short: Wayland socket paths are limited to 108 bytes. Never export a temporary `XDG_CONFIG_HOME` in the same shell subshell as `git commit`.
- Never stop or replace the wallpaper running on the desktop, and never change the desktop's compositor config, to test.
- Play wallpapers in a headless compositor, not on the desktop: [skills/headless-check](../skills/headless-check/SKILL.md).
- Before merging a change to rendering, compare a branch build with a main build on the same wallpapers: same load errors, only the intended image changes, and memory per process (RSS plus the GPU's `drm-memory-*` from `/proc/<pid>/fdinfo`). Compare memory only on the same GPU.
