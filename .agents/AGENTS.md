# Agent guide for rust-lwpe

rust-lwpe plays Steam Wallpaper Engine wallpapers on Wayland with a Rust and Vulkan renderer, at far less memory than other players. Read the [README](../README.md) for what it does and the [user guide](../docs/user-guide.md) for how it behaves.

## Rules

Follow these exactly. Each file is short.

- [rules/building.md](rules/building.md): how to decide between designs, and what not to build
- [rules/testing.md](rules/testing.md): tests, isolated test runs, comparing with main
- [rules/git.md](rules/git.md): branches, commits and pull requests
- [rules/releases.md](rules/releases.md): only when the maintainer asks, and how
- [rules/feature-list.md](rules/feature-list.md): keeping `docs/we-features.md` honest

## Skills

- [skills/headless-check](skills/headless-check/SKILL.md): play wallpapers in a private headless compositor and compare a branch with main
- [skills/release](skills/release/SKILL.md): cut and verify a release
- [skills/feature-recount](skills/feature-recount/SKILL.md): recount the done percentage of `docs/we-features.md`

## Where things are

| Path | What |
|---|---|
| `src/` | the daemon and CLI: Wayland (`wl.rs`), Vulkan (`vk.rs`, `render.rs`), scene, package and texture parsing, SceneScript (`script.rs`), particles, text, models, audio, video, web, playlists |
| `gui/` | the desktop app (eframe) |
| `shaders/` | built-in shaders, compiled to SPIR-V by `build.rs` with `glslc` |
| `contrib/` | systemd unit, desktop file, icon, web helper, AppImage build |
| `tools/` | benchmark and comparison scripts, memory tracker |
| `docs/` | user guide, design decisions, measurements, feature list, file formats |

A maintainer may keep local notes in `docs/dev/` (gitignored). When `docs/dev/STATUS.md` exists, read it after this file; its local rules apply too.
