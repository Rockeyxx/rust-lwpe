# Wallpaper Engine features in rust-lwpe

This list compares rust-lwpe with Wallpaper Engine 2.8.42 (its settings, its SceneScript API and the scenes in one Workshop library). It was last counted for v1.14.0.

In v1.14.0 (plus unreleased changes): 58 features, 40 done, 9 partly done and 9 missing, so 77% is done and 23% is still to do. Most of the missing features are app settings; the scene features that installed wallpapers use are mostly done.

Each feature counts as 1 when it is done, as 0.5 when only part of it is done, and as 0 when it is missing. Not counted: Windows-only settings, the editor, browsing the Workshop (Steam does that), application wallpapers, Take screenshot and the wallpaper and lock screen image.

## Scenes

| Feature | Status | Not done yet |
|---|---|---|
| Image and solid colour layers | done | |
| Effects and materials (Wallpaper Engine shaders, several passes) | done | |
| Particle systems | done | |
| Text layers | done | |
| Puppet warp and bone animation | done | |
| Sound layers | done | |
| Audio reactivity | done | |
| Video in scenes | done | |
| Mouse input and camera parallax | done | |
| User options of a wallpaper | done | |
| SceneScript | partly | 398 of the 626 API members exist (`createModelData`, `applyData`, `registerAsset` added; `createLayer` builds dynamic `POSITION + UV_VEC4` model layers) |
| Keyframe animation (timelines) | done | |
| Bloom (standard, and HDR at Post-processing Ultra) | done | |
| Camera shake and zoom | partly | custom 3D `scene.json` cameras (`eye`/`center`/`up`, `nearz`/`farz`) and WE 3D shake math (`0x140199580`) are built; synthetic 3D shake shifted geometry (not yet checked side-by-side in WE), and non-ortho scenes without a valid camera keep the pixel-distance fallback |
| Lights on image layers | done | |
| PBR mask maps (metallic, roughness, reflection, emissive) | done | |
| 3D models | partly | static 3D meshes (`vflags = 0xf`, plus `MDLV0004` format `9` pos+UV); animated (skinned) models and orthographic models not built |
| Shadows | partly | point and directional lights, image layers as casters |
| Light cookies | missing | |
| Lit particles | missing | |
| Perspective image layers | done | |
| Light-shaft layers (`shape` layers) | done | |
| Camera paths and camera fade | missing | |
| Soft shadows (PCSS) | missing | |
| Ambient occlusion (SSAO) | missing | |
| Volumetric lighting | missing | |
| Reflections | missing | |
| HDR output to the screen | missing | |

## Wallpaper types and options

| Feature | Status | Not done yet |
|---|---|---|
| Video wallpapers | done | |
| Web wallpapers | done | |
| Workshop presets | done | |
| Scaling and position | done | |
| Flip, colour and image filter | done | |
| Playback rate | done | |
| Volume | done | |

## App

| Feature | Status | Not done yet |
|---|---|---|
| Library with previews and search | done | |
| Playlists | done | |
| Playback rules (focused, maximized, fullscreen, audio, battery) | done | |
| Display asleep rule | done | |
| Application rules | partly | `play`/`mute`/`pause`/`stop`/`loadwallpaper`/`loadplaylist`/`loadprofile` matching window `app_id` (`running`, `focused`, `maximized`, `fullscreen`, including unfocused `maximized`/`fullscreen` while keeping global rules focus-gated) or uncorked, unmuted `pactl` stream names (`audio`, works without a window, 5 s hold, skips `parec` when global audio is `play`; `play` does not exempt from the global `audio` rule); no non-audio headless processes |
| Multiple monitors (own wallpaper, duplicate, extend) | done | |
| Monitor splits | partly | equal `cols×rows` grid splits (1..=4 per axis); no arbitrary split lines or web wallpapers in split regions |
| More display actions (mute one display, copy, swap, flip a clone) | done | |
| Profiles | done | |
| Local presets | done | |
| Hotkeys | partly | compositor key bindings via CLI (`play`, `playlist`, `profile`, `stop`, `pause`, `mute`, `next`); no built-in global grab or toggle audio recording |
| Tray menu | missing | |
| Start at login | done | |
| FPS limit | done | |
| Now playing (media integration) | done | |
| Media blocklist | done | |
| Texture resolution | done | |
| Anti-aliasing (MSAA) | done | |
| Audio recording settings | done | |
| Audio output device | partly | routes scene, video and custom sound via `pacat --device=<sink>` and passes `PULSE_SINK` to the web helper (PulseAudio / `pipewire-pulse` only; native `pipewiresink` is unaffected; WE itself only has an on/off toggle and reload-on-change setting) |
| Process priority | done | |
| Pause when GPU memory runs out | partly | pauses active playback with hysteresis via `VK_EXT_memory_budget` (DRM sysfs fallback) rather than unloading GPU textures; no desktop alert dialog (logs to stderr and reports `vram_paused` in `status`) |
| Play in a window | done | |
