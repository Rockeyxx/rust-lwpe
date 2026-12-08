# Design decisions

Choices made while building the first version. Measurements behind them are in `measurements.md`.

## License: GPL-3.0-or-later

rust-lwpe ports format logic from [linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine), which is GPL-3.0, so rust-lwpe is GPL-3.0-or-later. No Wallpaper Engine binaries, assets, Workshop items or decompiled code are part of this repository.

## Vulkan through `ash`, Wayland through `wayland-client`

- `ash` gives direct control over where each texture lives. Textures go to `DEVICE_LOCAL` memory and the CPU copy is dropped right after upload.
- Wayland only: one `zwlr_layer_shell_v1` surface on the background layer, anchored to all edges, with an empty input region so clicks reach the desktop. No GLFW, SDL or EGL.
- Vulkan 1.3 core features only (dynamic rendering, synchronization2), so there are no render-pass objects.

## Load only the GPU driver that draws

Before the Vulkan loader starts, rust-lwpe sets two loader variables unless the user already set them:

- `VK_LOADER_DRIVERS_SELECT` to the Mesa driver of the boot GPU (`boot_vga` = 1 in sysfs: `*radeon*` for AMD, `*intel*` for Intel). On this laptop that is the integrated Radeon, so the NVIDIA driver is never mapped and the dGPU can sleep.
- `VK_LOADER_LAYERS_DISABLE=~implicit~`, so overlays such as MangoHud are not injected into a wallpaper.

On the floor spike this cut RSS from 82.6 MB to 31.3 MB. `RUST_LWPE_GPU=discrete` turns the driver choice off.

## Draw straight into the swapchain

Image layers and particles are textured quads drawn directly into the swapchain image. The reference allocates two framebuffers per image layer; rust-lwpe will only allocate offscreen targets for layers whose effects need them.

## Render only when something changes

- Scenes without particles or animated textures are drawn once and then only on resize.
- Animated scenes draw at `--fps` (default 30) and only after the compositor's frame callback, so a hidden output stops drawing.

## Stream textures during load

Each image of a `.tex` is decoded, uploaded and freed before the next one, and the staging buffer is filled in place. On the 8192 x 8192 animated atlases (items 2832821640, 3367563743) this cut the load peak from 1577 MB to 332 MB RSS.

## Controller: a CLI that exits

- `rust-lwpe daemon` is the long-running process (systemd user unit in `contrib/rust-lwpe.service`).
- Every other command (`list`, `play`, `stop`, `status`, `quit`) connects to `$XDG_RUNTIME_DIR/rust-lwpe.sock`, sends one line, prints the reply and exits. Replies are one JSON object per line. `list` and `status` accept `--json` for a future Omarchy QML plugin.
- The last played wallpaper is stored in `$XDG_STATE_HOME/rust-lwpe/current` and restored when the daemon starts.
- One output per daemon for now. Multi-monitor is a later step.

## Being strict at trust boundaries

Workshop files are untrusted input. Lengths and counts are checked before allocation, LZ4 output size is capped, package entries must lie inside the file, mip byte counts must match their dimensions, and asset paths with `..` are refused.

## Optional out-of-process helpers for audio, video and web

Video (`type: "video"`), web (`type: "web"`), and system audio spectrum capture (`parec`) stay outside the `rust-lwpe` binary. When a scene has no audio shader uniforms and no `registerAudioBuffers` script calls, `AudioMonitor` is not started. When a video wallpaper plays, `ffmpeg` decodes NV12 frames on one thread over a pipe into two GPU planes (`R8_UNORM` and `R8G8_UNORM`) on the existing swapchain. When a web wallpaper plays, `rust-lwpe` detaches its layer buffer (`wl::Layer::hide`), spawns the standalone `rust-lwpe-web` WebKitGTK helper on `wlr-layer-shell`, and re-configures (`wl::Layer::show`) when switching back to a scene or video. Neither FFmpeg nor WebKitGTK is linked into `rust-lwpe`.

## Shortcuts with known limits

- Background `sound` layers inside scene packages are skipped with a log note (`--silent` parity).
- Cursor parallax and mouse click/hover events are not forwarded to scripts or layers yet.
- Scene scripts initialize user properties from `project.json` defaults and `applyUserProperties`, without a live property editor.
- Custom particle simulation blocks outside the core set (`turbulence`, `controlpointattract`) fall back to the remaining active emitters and forces (`particles.md`).
