# rust-lwpe

Plays Steam Wallpaper Engine wallpapers (scenes, videos and web pages) on Linux Wayland desktops, using a fraction of the memory of other players.

![The rust-lwpe desktop app with a wallpaper's options open](docs/images/gui.png)

## Less memory

On a 24-wallpaper Workshop library on an AMD integrated GPU, 17 of the 18 scenes used 4.6 to 50.1 MB of private memory, against 68 to 1399 MB in `linux-wallpaperengine` r627.

![rust-lwpe memory use against linux-wallpaperengine r627 across ten wallpapers](docs/images/benchmark.svg)

How:

- **One GPU driver, no overlays.** Only the boot GPU's Vulkan driver is loaded and implicit layers are off, which took the idle process from 121.4 MB to 31.3 MB.
- **Textures live on the GPU.** Each texture is decoded, uploaded and freed one image at a time. An 8192 x 8192 animated atlas peaked at 332 MB instead of 1577 MB while loading.
- **Nothing extra linked in.** Video (`ffmpeg`), web pages (a WebKit helper) and audio capture (`parec`) run as separate processes, and only for wallpapers that need them.
- **Draws only when needed.** A still scene is drawn once. An animated scene stops drawing while it is hidden. Playback rules can pause the wallpaper or unload it completely while a fullscreen app runs.
- **The controls exit.** The CLI and the app send a command and close; only the daemon keeps running.

Methods and full numbers: [docs/measurements.md](docs/measurements.md).

## Features

- **Scenes:** image, text (with multi-script fallback, BiDi, emoji and justification), particle (including lit `genericparticle` and `genericropeparticle`), puppet, light-shaft and perspective/3D model layers (including custom and Wallpaper Engine default `camera: null` 3D cameras, static, skinned, orthographic and multi-mesh `.mdl` files, and dynamic `createModelData` geometry); Wallpaper Engine's shaders and effects; SceneScript (`578/626` API members, with live light, particle control point and burst, video texture, animation layer, cursor propagation and `clearenabled` wiring); keyframe animation; camera paths (including camera layer `path` files, `globalanimations` shared clocks, path `events` firing `animationEvent`, camera-layer animation, 2D view rotation) and camera fade; lights, light cookies, spot, point, directional, skinned 3D model and puppet image-layer shadows, 5-level shadow quality (`disabled` to `ultra`) and optional PCSS soft shadows at High and Ultra; bloom, including HDR bloom; camera shake (2D and 3D); audio reactivity; mouse input and parallax.
- **Videos and web wallpapers,** with their sound.
- **Per-wallpaper options:** the wallpaper's own settings, scaling and position, volume or a custom sound, playback rate, flip, color and image filters.
- **The app:** library with previews, search, filters and sorting; local presets (save, load and JSON/Base64 share); profiles (save/load display layout, wallpapers, playlists and wallpaper options); playlists (timer, time of day, day of week, day and night including empty-half parity, at login, never, change while paused, change when a video ends, 27 GPU transitions plus `None`/`Random`, local presets and `propertyPresets` per entry); multiple monitors, monitor splits (equal grids and split lines at any position, including single-region, duplicated and rectangular extended web wallpapers), and display actions (per-display mute, copy, swap, flip a clone); playback rules (fullscreen apps, audio, battery, display asleep, pause when GPU memory runs out with unload and notification) and per-app rules (matching windows, audio streams with 3 s hold and `play` exemption, and headless `/proc` processes for `running`, including unfocused `maximized`/`fullscreen`, and `loadwallpaper`/`loadplaylist`/`loadprofile`); texture resolution (`full`, `half`, `auto`, including perspective scenes); anti-aliasing MSAA (`none`, `x2`, `x4`, `x8`); shadow quality and soft shadows (PCSS); process priority (`normal`, `belownormal`); audio output (including PipeWire web audio) and recording device settings; built-in D-Bus tray menu (`StatusNotifierItem`); built-in global hotkeys via XDG `GlobalShortcuts` portal (**Settings > Hotkeys**) plus CLI commands (`pause`, `mute`, `recording`, `next`, `profile`, `split`); play in a window (CLI `run --window` and app button for scenes, videos and web pages); now-playing info with media blocklist; start at login; keyboard navigation with keys you can change.

About 91% of Wallpaper Engine's features are done; most of what is missing is optional 3D rendering effects. See [docs/we-features.md](docs/we-features.md).

## Requirements

- A Wayland compositor with `wlr-layer-shell`: Hyprland, Sway, or KDE Plasma 6. GNOME is not supported.
- A Vulkan 1.3 driver.
- Wallpaper Engine installed through Steam, with the wallpapers you want subscribed in the Workshop.
- Optional, from your distro: `ffmpeg` for video and sound, `pacat` for sound, `parec` and `pactl` for audio reactivity, `busctl` and `curl` for now playing, WebKitGTK 4.1 and gtk-layer-shell for web wallpapers.

## Install

### AppImage

Download `rust-lwpe-x86_64.AppImage` from the [releases page](https://github.com/Rockeyxx/rust-lwpe/releases). It needs glibc 2.35 or newer.

```sh
chmod +x rust-lwpe-x86_64.AppImage
./rust-lwpe-x86_64.AppImage                # opens the app, which starts the wallpaper daemon
./rust-lwpe-x86_64.AppImage play <id>      # with arguments it is the CLI
```

Turn on **Start at login** in the app's settings to start it with your desktop.

### From source

Needs Rust (edition 2024) and `glslc` (shaderc).

```sh
cargo install --path .        # rust-lwpe: daemon and CLI
cargo install --path gui      # rust-lwpe-gui: the app (optional)
# web wallpapers (optional):
gcc -O2 contrib/rust-lwpe-web.c -o ~/.local/bin/rust-lwpe-web $(pkg-config --cflags --libs webkit2gtk-4.1 gtk-layer-shell-0)
mkdir -p ~/.config/systemd/user && cp contrib/rust-lwpe.service ~/.config/systemd/user/
systemctl --user enable --now rust-lwpe   # runs the daemon now and at every login
```

To build the AppImage in a Debian 12 container, so it runs on older distros:

```sh
podman build -t rust-lwpe-appimage -f contrib/appimage.Containerfile contrib
podman run --rm -v "$PWD":/src -w /src rust-lwpe-appimage sh contrib/build-appimage.sh
```

## Quick start

```sh
rust-lwpe list            # your Workshop wallpapers
rust-lwpe play <id>       # play one
rust-lwpe status          # what each screen shows, and memory use
rust-lwpe stop
```

If your desktop draws its own wallpaper over rust-lwpe, or a Steam library on another drive is not found, see the [user guide](docs/user-guide.md). It covers every command, the app, playlists, monitors, sound, playback rules, KDE and the config files.

## Repository

| Path | What |
|---|---|
| `src/` | the daemon and CLI: Wayland, Vulkan renderer, scene, package and texture parsing, SceneScript, particles, text, models, audio, video, web, playlists |
| `gui/` | the desktop app |
| `shaders/` | built-in shaders, compiled at build time |
| `contrib/` | systemd unit, desktop file, icon, web helper, AppImage build |
| `tools/` | benchmark and comparison scripts, memory tracker |
| `docs/` | [user guide](docs/user-guide.md), [design decisions](docs/decisions.md), [measurements](docs/measurements.md), [feature list](docs/we-features.md), [file formats](docs/formats/) |
| `.agents/` | rules and skills for AI coding agents; `.claude/` points Claude Code to them |

## Contributing

rust-lwpe follows its maintainer's desktop and Workshop library. Bug reports are welcome as issues, and fixes as pull requests from a fork. The rules for changes are in [.agents/AGENTS.md](.agents/AGENTS.md).

## License

GPL-3.0-or-later. Some format knowledge comes from [linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine). Wallpaper Engine and Workshop content belong to their owners and are not part of this repository.
