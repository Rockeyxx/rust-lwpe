# rust-lwpe

A low-memory renderer for Steam Wallpaper Engine wallpapers on Linux Wayland compositors with `wlr-layer-shell` (Hyprland, sway; KDE Plasma 6 through the bottom-layer setting below). It draws scenes with Vulkan on the background layer and runs as a systemd user service; a small CLI controls it and exits.

On a 24-item Workshop library on an AMD integrated GPU, 17 of the 18 scene wallpapers ran at 4.6 to 50.1 MB of private memory (`293 MB` for an 8192 x 8192 5-frame atlas) against 68 to 1399 MB in `linux-wallpaperengine`. Video (`ffmpeg`) and web (`rust-lwpe-web`) wallpapers launch as separate optional processes and add zero linked dependencies to the main binary. Details and methods are in [docs/measurements.md](docs/measurements.md).

About 47% of Wallpaper Engine's features are done and 53% are still to do (v1.5.1). Most of what is missing is app settings, such as hotkeys, profiles and a tray menu. The list and how it is counted are in [docs/we-features.md](docs/we-features.md).

![rust-lwpe memory use against linux-wallpaperengine r627 across ten wallpapers](docs/images/benchmark.svg)

Supports image and solid layers, WE GLSL material and effect passes with ping-pong and full-frame composition, sprite/trail/refract particles, text objects (`fontdue`), `SceneScript` (`rquickjs`) with keyframe animation, puppet meshes and bone animations (`MDLV0019..0023`), static 3D models, point, spot, tube and directional lights with spot light shadows, bloom, camera shake, system audio spectrum capture (`parec`), plus optional external video and web helpers. Workshop presets, which reuse another item's wallpaper with their own option values and files, play with that wallpaper once it is subscribed too.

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
| `rust-lwpe play <id or folder> [--output NAME]` | play a scene, video, or web wallpaper, on the first screen or on screen NAME |
| `rust-lwpe playlist <name> [--output NAME]` | play a saved playlist, on the first screen or on screen NAME |
| `rust-lwpe stop [--output NAME]` | show nothing on the first screen or on screen NAME |
| `rust-lwpe status [--json]` | what each screen shows and the daemon's memory |
| `rust-lwpe quit` | stop the daemon |
| `rust-lwpe autostart [on\|off]` | start the daemon at login; without an argument, print `on` or `off` |
| `rust-lwpe daemon [--output NAME] [--fps N] [--layer background\|bottom\|above]` | the background service |
| `rust-lwpe run <id or folder> [--output NAME] [--fps N] [--layer background\|bottom\|above]` | play in the foreground, for testing |

Each screen's last played wallpaper comes back when the daemon restarts.

## Playlists

A playlist changes a screen's wallpaper on its own, either every so many hours and minutes (in random order or in list order) or by time of day, where each wallpaper starts at a time you set. Make one with **Playlists** in the app: create it, select wallpapers in the grid and add them, set the times, then **Play playlist**. Each screen follows its own playlist, and it comes back when the daemon restarts. Playing a single wallpaper or `stop` on that screen ends its playlist. A paused or stopped screen changes only once it plays again.

Playlists are saved in `~/.config/rust-lwpe/playlists/<name>.json` in Wallpaper Engine's playlist format. A playlist copied from Wallpaper Engine's `config.json` plays here too, with its Windows paths matched to your Workshop folder; of its modes, only the timer and time of day are supported so far.

## Desktop app

![The rust-lwpe desktop app with a wallpaper's options open](docs/images/gui.png)

`rust-lwpe-gui` is an optional window on top of the CLI. It shows the Workshop library with previews, plays a wallpaper on double-click, edits a wallpaper's options, and has one button that starts or stops the wallpaper. Closing the window leaves the wallpaper running.

```sh
cargo install --path gui
rust-lwpe-gui
```

It runs the `rust-lwpe` next to its own binary, or the one on `PATH`.

The AppImage on the [releases page](https://github.com/Rockeyxx/rust-lwpe/releases) holds the CLI, the app and the web helper. Started with arguments, it acts as the CLI. It needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 and later) and a Vulkan 1.3 driver. Video wallpapers and scenes with video need `ffmpeg`, wallpaper sound needs `ffmpeg` and `pacat`, audio reactivity needs `parec`, and web wallpapers need WebKitGTK 4.1 and gtk-layer-shell, all from your distro.

`contrib/build-appimage.sh` builds it into `target/rust-lwpe-x86_64.AppImage` when `appimagetool` is installed, or into `target/AppDir` otherwise. To build it on Debian 12 so it runs on older distros:

```sh
podman build -t rust-lwpe-appimage -f contrib/appimage.Containerfile contrib
podman run --rm -v "$PWD":/src -w /src rust-lwpe-appimage sh contrib/build-appimage.sh
```

## Start at login

`rust-lwpe autostart on`, or **Start at login** in the app's settings, writes `~/.config/autostart/rust-lwpe.desktop`, which starts the daemon when you log in. It points at the AppImage when you run the AppImage, otherwise at the `rust-lwpe` binary. Each time the daemon starts, it updates the file to its own path, so after you update or move the AppImage, open the new one once. `rust-lwpe autostart off` removes the file. Use this or the systemd unit from Getting started, not both.

## Desktop wallpaper

Your desktop may draw its own wallpaper, such as Omarchy's shell, `swaybg` or `hyprpaper`. When it starts after rust-lwpe, as it can at login, it covers the wallpaper. **Override desktop wallpaper** in the app's settings (`override_wallpaper`, on by default) draws rust-lwpe one layer higher, on the compositor's bottom layer, so it stays on top; the mouse still reaches the wallpaper. Turn it off to draw on the background layer as before. The equivalent flag is `--layer above`.

## Wallpaper Engine folder

rust-lwpe plays wallpapers made for Wallpaper Engine but does not run Wallpaper Engine itself. It needs Wallpaper Engine installed through Steam and the wallpapers you want subscribed in the Workshop. From that install it reads two folders: the Workshop folder with your wallpapers and Wallpaper Engine's `assets` folder, which scene wallpapers need.

It looks for them in this order:

1. `RUST_LWPE_WORKSHOP` and `RUST_LWPE_ASSETS`, when set.
2. The Wallpaper Engine folder saved in the app's settings.
3. The usual Steam locations: `~/.local/share/Steam`, Flatpak Steam and `~/.steam/steam`.

A Steam library on another drive is not found automatically. In the app, open **Settings**, press **Browse…** and pick the Wallpaper Engine folder, the one Steam opens from Wallpaper Engine's **Manage → Browse local files**. Its path ends in `steamapps/common/wallpaper_engine`, for example `~/.local/share/Steam/steamapps/common/wallpaper_engine`. **Clear** goes back to automatic detection. Without the app, put the same path in `wallpaper_engine` in `settings.json`.

## Sound

Wallpaper sound starts muted. Turn off **Mute all wallpapers** in the app's settings to hear it. While that is on, no audio process runs. Each video wallpaper with a sound track, each scene with sound and each web wallpaper then has its own **Volume** (0 to 100, 50 by default) in its options, as in Wallpaper Engine. Sounds fade in over half a second, so a click at the very start of a sound file is not heard. Video wallpapers play their sound track, and scene wallpapers play their sound layers. Web wallpapers play their own sound through WebKit, including Web Audio, which needs GStreamer's PulseAudio plugin (`gst-plugins-good` on Arch); **Mute all wallpapers** and the playback rules mute them too.

Any wallpaper can also play a sound of your choice: pick a file under **Custom sound** in its options, and **Clear** removes it. The file loops while the wallpaper plays, replaces the wallpaper's own sound, and gets a **Volume** option, even on a wallpaper that had no sound before. Any file `ffmpeg` can play works, including the sound track of a video.

Scene scripts can start, pause and stop sounds, so music players built into wallpapers work: a paused song resumes where it stopped, and the next song starts when one ends. A volume a script sets applies the next time that sound starts.

Wallpapers that show what you are playing get it from any MPRIS player, such as Spotify, a browser or mpv: the title, artist, play state, progress and album art. This needs `busctl` (part of systemd), and album art from the web needs `curl`. Wallpapers that don't use it never start the check.

Sound fades in and out over 10 milliseconds, so starting, pausing and stopping it does not click. A muted wallpaper keeps playing silently, so a video's sound stays in step with its picture.

Scenes that react to sound record what your system plays with `parec`. Their **Audio reactive** option (on by default) turns this off for that wallpaper: no recording process starts, and the scene reacts as if nothing were playing. It shows only for scenes that use sound this way.

## Web wallpaper folders and files

A web wallpaper option that takes a folder, such as a slideshow folder, gets the folder's files the way Wallpaper Engine sends them, subfolders included: images (png, apng, jpg, jpeg, bmp, gif, svg, webp), or videos (webm, ogv) when the option asks for videos. The folder is watched, so files you add, rename or delete reach the wallpaper while it runs.

The file picker for a file option opens filtered to what the wallpaper asks for: images unless it asks for videos, and sound files for **Custom sound**. **All files** stays available as a second choice in the picker.

## Video in scenes

Some scene wallpapers draw a video on one of their layers, such as 3648491942, whose main layer is an 8K (7680 x 2160) 60 fps video. These need `ffmpeg`. rust-lwpe decodes the video at the size it appears on screen, at most 4096 pixels wide.

A video larger than the screen plays straight away while a smaller copy is made in the background. Once the copy is ready, rust-lwpe switches to it and uses it from then on. Copies are kept in `~/.cache/rust-lwpe/video/`. For 3648491942 on a laptop with 16 CPU threads, the first play used about 7 cores for the video and 5 more, at low priority, for the copy. The copy took 6 minutes and 15 MB, and playing it used about a quarter of a core. Neither of that laptop's GPUs (AMD Radeon Vega and NVIDIA RTX 3050) decodes H.264 wider than 4096 pixels, so the 8K original decodes in software.

Like Wallpaper Engine, a video stops decoding when its layer has not been drawn for 30 frames, and its own sound stays silent.

## Multiple monitors

With more than one screen connected, **Settings > Displays** lists each screen with one of three modes:

- **Own wallpaper**: the screen plays its own wallpaper. Pick it in **Play on** above **Set as wallpaper**, or pass `--output NAME` to `play`.
- **Duplicate**: the screen mirrors another screen. A mirror of a different shape is cropped to fill it, around the centre, and a mirror of a different size is scaled, so it can look a little softer.
- **Extend**: one wallpaper spans this screen and the screen it extends, laid out as the screens are placed on your desktop. The picture covers the box around both screens, so parts of it that fall in a gap or beside a smaller screen are not shown.

The first time a screen is plugged in, it duplicates the first screen, the leftmost one (then the topmost). Each screen's mode and its wallpaper are saved for that monitor by make and model, so unplugging it and plugging it back restores both. Two monitors of the same make and model are told apart by their connector name, such as `DP-1`.

A mirrored or extended group draws its wallpaper once and copies it to each screen. The copy costs one extra image the size of the picture in GPU memory, about 8 MB for a 1080p mirror. Web wallpapers draw themselves, so a web wallpaper runs one browser helper on each screen of its group, each taking 100 MB or more; Extend then shows the whole page on each screen, and only the helper on the screen the others follow plays sound.

`play` and `stop` without `--output` act on the first screen. `--output` with a screen that duplicates or extends another fails and names the screen it follows; set it to **Own wallpaper** first. **Only this screen** in the settings (`output` in `settings.json`, or `daemon --output NAME`) limits rust-lwpe to one screen. Multiple monitors were tested in a headless Sway session with two virtual screens: own wallpapers, mirrors, Extend, unplugging and plugging in screens, and per-screen playback rules.

## Screen shape

When a wallpaper and the screen have different shapes, the **Scaling** option at the top of each scene or video wallpaper's options decides what you see:

- **Fill (crop)** (the default) covers the screen and crops what does not fit.
- **Fit (bars)** shows the whole wallpaper and leaves bars at two edges. **Bars** sets what fills them: **Black** (the default) or **Edge pixels**, which stretch the wallpaper's outermost row or column across each bar, so a blue sky stays blue.
- **Stretch** fills the screen exactly and distorts the wallpaper.
- **Center** shows the wallpaper at its own size. **X** and **Y** move it across the screen.
- **Free** shows it at a size set by **Zoom** (0 to 200, 100 by default; lower is smaller), moved by **X** and **Y**.

With Fill and Fit, **Position** (0 to 100, 50 by default) slides the wallpaper along the side that is cropped or barred. As in Wallpaper Engine, it shows only when the wallpaper and the screen have different shapes, since otherwise nothing is cropped or barred; while rust-lwpe isn't running, the app can't tell the screen's shape and shows it anyway. These sliders move the wallpaper the same way as in Wallpaper Engine 2.9.3, checked side by side on Windows. Web wallpapers lay themselves out, and 3D scenes (scenes without a flat 2D camera) fill the screen their own way, so neither has these options. When the screen crops part of a scene, text the scene pins to an edge or corner of the screen moves with that edge, as in Wallpaper Engine, so a clock pinned to the top right stays in view. On a screen with the wallpaper's own shape, Fill, Fit and Stretch look the same. In tests on a 2560 x 1080 screen, Fit with edge pixels used the same memory and GPU memory as Fill.

## Flip, colour and image filter

Each wallpaper's options also have these, as in Wallpaper Engine:

- **Flip** mirrors the wallpaper left to right. On scenes the mouse is mirrored too, so hover and clicks still land on the right spot.
- **Color**, when turned on, shows **Brightness**, **Contrast**, **Saturation** and **Hue** sliders (0 to 100, 50 by default, which leaves the picture unchanged).
- **Image filter** (scenes and videos) applies one of Wallpaper Engine's 25 colour filters, such as Amber or Sepia Modern, at a **Filter strength** of 0 to 100. The filters are read from your Wallpaper Engine install, so a filter shows no change if that install can't be found.

Flip costs nothing. Color and the filter add one drawing pass to scenes, and only while one of them is on; videos apply them while drawing each frame. On web wallpapers, Flip and Color use the browser's own CSS filters, which are close to Wallpaper Engine's but not identical.

## Mouse

Scenes that react to the mouse get the pointer position and the left button while the pointer is over bare desktop, scenes with camera parallax shift their layers by depth as the pointer moves, and scene scripts get hover, press, release, click and drag events on their layers, so buttons and sliders work. Over a window, they keep the last position. The **Mouse** option (on by default) turns this off for that wallpaper; it shows only for scenes that use the mouse. With **Fix for KDE**, the wallpaper never takes mouse input, so desktop icons and clicks keep working.

## Particles and playback rate

Scenes with particle systems, such as snow, dust or sparks, get a **Particles** option (on by default), as in Wallpaper Engine. Turned off, the scene skips its particle systems when it loads, so they are never simulated or drawn. Sleepy Anya (2818536820) loads 6 layers with particles and 3 without.

**Playback rate** (10 to 200, 100 by default) speeds a scene or a video wallpaper up or slows it down. A video's own sound keeps its normal speed.

## Playback rules

The **Playback** settings decide what the wallpaper does while another app needs the screen or the speakers, like Wallpaper Engine's playback settings. Each of these situations has its own choice:

| Situation | Default | `settings.json` key |
|---|---|---|
| Other app focused | Keep running | `playback_focused` |
| Other app maximized | Pause | `playback_maximized` |
| Other app fullscreen | Stop | `playback_fullscreen` |
| Other app playing audio | Mute | `playback_audio` |
| Laptop on battery | Keep running | `playback_battery` |

The choices are:

- **Keep running** (`"play"`) changes nothing.
- **Mute** (`"mute"`) silences the wallpaper. It keeps playing, so its sound continues from the right place when the situation ends.
- **Pause** (`"pause"`) keeps everything in memory but stops it: no frames are drawn, and the wallpaper's processes are frozen. When the situation ends, everything continues from where it stopped, including a sound track mid-way through.
- **Stop (free memory)** (`"stop"`) unloads the wallpaper, so its memory, its GPU memory and its video, sound, audio capture and web helper processes are all freed. When the situation ends, the wallpaper loads again and starts over; the scenes, videos and web wallpapers tried so far took 0.1 to 0.8 seconds. In one test, the 8K video scene 3648491942 went from 470 MB of memory and 260 MB of GPU memory to 19 MB and none, and Persona (2955378002) freed 1.8 GB of GPU memory.

With more than one screen, **Apply to** (`playback_screens`) sets where the window rules look. **Each screen** (`"each"`, the default) applies them per screen, so a fullscreen game on one screen stops only the wallpaper there; a mirrored or extended group pauses or stops only when every screen in it would. **All screens** (`"all"`) applies a window on any screen to every wallpaper.

When several situations apply at once, the strongest choice wins, in the order above. For audio, every 2 seconds rust-lwpe listens to the other apps' audio streams for a moment, and the situation lasts until 5 seconds after they go quiet. A stream that is open but silent, such as an idle voice chat, does not count.

A laptop counts as on battery when its charger is unplugged; rust-lwpe checks every 5 seconds, and only when this rule is not **Keep running**. The window situations need `wlr-foreign-toplevel-management` (Hyprland, Sway) or Plasma's window management protocol (KDE Plasma 6); on other compositors they do nothing. Settings saved by earlier versions keep their meaning: the old fullscreen choice and its mute option become **Other app fullscreen**, and turning off the old automatic mute becomes **Keep running** for audio.

## KDE Plasma

Plasma 6 supports `wlr-layer-shell`, but its own desktop can cover the background layer and hide the wallpaper. It has been tested only against KWin 6.8.4 in a virtual session, not yet on a Plasma desktop. Turn on **Fix for KDE** in the app's settings, or pass `--layer bottom`, to draw on the bottom layer instead. Desktop icons are then covered. GNOME does not support `wlr-layer-shell`, so rust-lwpe does not run there.

## Configuration

| Variable | Default |
|---|---|
| `RUST_LWPE_WORKSHOP` | `steamapps/workshop/content/431960` in the Steam library found as described in [Wallpaper Engine folder](#wallpaper-engine-folder) |
| `RUST_LWPE_ASSETS` | `steamapps/common/wallpaper_engine/assets` in the same library |
| `RUST_LWPE_GPU=discrete` | use the discrete GPU instead of the integrated one |

Saved settings live in `~/.config/rust-lwpe/settings.json` (`fix_for_kde`, `override_wallpaper`, `fps`, `output`, `discrete_gpu`, `wallpaper_engine`, `muted`, the five `playback_` keys, `playback_screens`, and `displays`, which maps a monitor's make and model to `{"mode": "own"}`, `{"mode": "duplicate", "of": "<make> <model>"}` or `{"mode": "extend", "of": "<make> <model>"}`); command-line flags override them. The wallpaper each monitor plays is kept in `~/.local/state/rust-lwpe/screens.json`. A wallpaper's changed options live in `~/.config/rust-lwpe/wallpapers/<id>.json` and apply the next time it plays. The same file holds `_scaling` (`"fill"`, `"fit"`, `"stretch"`, `"center"` or `"free"`), `_position`, `_x` and `_y` (0 to 100), `_zoom` (0 to 200), `_bars` (`"black"` or `"edge"`), `_mouse` (`false` turns the mouse off), `_particles` and `_audio` (`false` turns particles or audio reactivity off), `_volume` (0 to 100), `_rate` (a scene's or video's **Playback rate**, 10 to 200, 100 by default), `_flip`, `_color`, `_brightness`, `_contrast`, `_saturation` and `_hue` (0 to 100), `_filter` (a filter's file name, such as `"lutx32_amber"`), `_filter_amount` (0 to 100) and `_sound` (the custom sound's full path).

By default only the boot GPU's Vulkan driver is loaded and implicit Vulkan layers are off. Setting `VK_LOADER_DRIVERS_SELECT` or `VK_LOADER_LAYERS_DISABLE` yourself overrides that.

## Documentation

- [docs/decisions.md](docs/decisions.md): design choices and their reasons
- [docs/measurements.md](docs/measurements.md): memory, GPU and image comparisons
- [docs/we-features.md](docs/we-features.md): Wallpaper Engine features, done and missing
- [docs/formats/](docs/formats/): the file formats as rust-lwpe reads them

## About this project

I built rust-lwpe for my own desktop and my own Workshop library, so it follows what I need. If it doesn't do something the way you want, fork it and make it yours. If you find a bug, open an issue; if you can fix it, send a pull request from your fork.

## License

GPL-3.0-or-later. Format knowledge comes in part from [linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine). Wallpaper Engine and Workshop content belong to their owners and are not part of this repository.
