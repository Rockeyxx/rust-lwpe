# rust-lwpe

A low-memory renderer for Steam Wallpaper Engine wallpapers on Linux Wayland compositors with `wlr-layer-shell` (Hyprland, sway). It draws scenes with Vulkan on the background layer and runs as a systemd user service; a small CLI controls it and exits.

On a 24-item Workshop library on an AMD integrated GPU, 17 of the 18 scene wallpapers ran at 4.6 to 50.1 MB of private memory (`293 MB` for an 8192 x 8192 5-frame atlas) against 68 to 1399 MB in `linux-wallpaperengine`. Video (`ffmpeg`) and web (`rust-lwpe-web`) wallpapers launch as separate optional processes and add zero linked dependencies to the main binary. Details and methods are in [docs/measurements.md](docs/measurements.md).

Supports image and solid layers, WE GLSL material and effect passes with ping-pong and full-frame composition, sprite/trail/refract particles, text objects (`fontdue`), `SceneScript` (`rquickjs`), puppet meshes and bone animations (`MDLV0019..0023`), system audio spectrum capture (`parec`), plus optional external video and web helpers.

## Getting started

Needs Rust with edition 2024 support, `glslc` (`shaderc`), the Vulkan loader, a Vulkan 1.3 driver, and Steam Wallpaper Engine assets. Optional helpers use `ffmpeg` + `ffprobe` for `video` wallpapers, `parec` for system audio reactivity, and `webkit2gtk-4.1` + `gtk-layer-shell-0` development packages so the build compiles `rust-lwpe-web` for `web` wallpapers.

```sh
cargo install --path .
# Optional (for `type = "web"` wallpapers when using `cargo install`):
# gcc -O2 contrib/rust-lwpe-web.c -o ~/.local/bin/rust-lwpe-web $(pkg-config --cflags --libs webkit2gtk-4.1 gtk-layer-shell-0)
mkdir -p ~/.config/systemd/user
cp contrib/rust-lwpe.service ~/.config/systemd/user/
systemctl --user enable --now rust-lwpe
rust-lwpe list
rust-lwpe play <workshop-id>
```

## Commands

| Command | Does |
|---|---|
| `rust-lwpe list [--json]` | list Workshop items; `-` marks items missing a file or helper |
| `rust-lwpe play <id or folder>` | play a scene, video, or web wallpaper |
| `rust-lwpe stop` | show nothing |
| `rust-lwpe status [--json]` | what is playing and the daemon's memory |
| `rust-lwpe quit` | stop the daemon |
| `rust-lwpe daemon [--output NAME] [--fps N]` | the background service |
| `rust-lwpe run <id or folder> [--output NAME] [--fps N]` | play in the foreground, for testing |

The last played wallpaper comes back when the daemon restarts.

## Configuration

| Variable | Default |
|---|---|
| `RUST_LWPE_WORKSHOP` | the first existing `steamapps/workshop/content/431960` under `~/.local/share/Steam`, Flatpak Steam or `~/.steam/steam` |
| `RUST_LWPE_ASSETS` | `steamapps/common/wallpaper_engine/assets` next to the Workshop folder |
| `RUST_LWPE_GPU=discrete` | use the discrete GPU instead of the integrated one |

By default only the boot GPU's Vulkan driver is loaded and implicit Vulkan layers are off. Setting `VK_LOADER_DRIVERS_SELECT` or `VK_LOADER_LAYERS_DISABLE` yourself overrides that.

## Documentation

- [docs/decisions.md](docs/decisions.md): design choices and their reasons
- [docs/measurements.md](docs/measurements.md): memory, GPU and image comparisons
- [docs/formats/](docs/formats/): the file formats as rust-lwpe reads them

## License

GPL-3.0-or-later. Format knowledge comes in part from [linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine). Wallpaper Engine and Workshop content belong to their owners and are not part of this repository.
