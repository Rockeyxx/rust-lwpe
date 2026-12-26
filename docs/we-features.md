# Wallpaper Engine features in rust-lwpe

This list compares rust-lwpe with Wallpaper Engine 2.8.42 (its settings, its SceneScript API and the scenes in one Workshop library). It was last counted for v1.11.0.

In v1.11.0: 58 features, 34 done, 12 partly done and 12 missing, so 69% is done and 31% is still to do. Most of the missing features are app settings; the scene features that installed wallpapers use are mostly done.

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
| SceneScript | partly | 359 of the 626 API members exist |
| Keyframe animation (timelines) | partly | `visible` timelines |
| Bloom (standard, and HDR at Post-processing Ultra) | done | |
| Camera shake and zoom | partly | shake in 3D scenes |
| Lights on image layers | done | |
| PBR mask maps (metallic, roughness, reflection, emissive) | done | |
| 3D models | partly | animated (skinned) models, models without perspective |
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
| Playlists | partly | presets per entry, day of week, day and night, change at login or when a video ends, change while paused, transitions |
| Playback rules (focused, maximized, fullscreen, audio, battery) | done | |
| Display asleep rule | done | |
| Application rules | partly | `play`/`mute`/`pause`/`stop` actions on mapped windows matching `app_id` (`running`, `focused`, and focus-gated `maximized`/`fullscreen`); no unfocused `maximized`/`fullscreen`, `audio` condition, background processes without a window, or load wallpaper/playlist/profile actions |
| Multiple monitors (own wallpaper, duplicate, extend) | done | |
| Monitor splits | missing | |
| More display actions (mute one display, copy, swap, flip a clone) | missing | |
| Profiles | partly | saves and loads display layout, wallpapers, and playlists under a name (`rust-lwpe profile <name>`, GUI **Profiles** window); does not snapshot per-wallpaper options |
| Local presets | done | |
| Hotkeys | partly | compositor key bindings via CLI (`play`, `playlist`, `profile`, `stop`, `pause`, `mute`, `next`); no built-in global grab or toggle audio recording |
| Tray menu | missing | |
| Start at login | done | |
| FPS limit | done | |
| Now playing (media integration) | done | |
| Media blocklist | done | |
| Texture resolution | partly | perspective scenes in Automatic mode use the orthographic area rule against the default 1920x1080 size instead of WE's screen-area rule |
| Anti-aliasing (MSAA) | done | |
| Audio recording settings | done | |
| Audio output device | partly | routes scene, video and custom sound via `pacat --device=<sink>` and passes `PULSE_SINK` to the web helper (PulseAudio / `pipewire-pulse` only; native `pipewiresink` is unaffected; WE itself only has an on/off toggle and reload-on-change setting) |
| Process priority | done | |
| Pause when GPU memory runs out | partly | pauses active playback with hysteresis via `VK_EXT_memory_budget` (DRM sysfs fallback) rather than unloading GPU textures; no desktop alert dialog (logs to stderr and reports `vram_paused` in `status`) |
| Play in a window | partly | CLI only (`rust-lwpe run <id> --window [--size WxH]`) for scene and video wallpapers; no GUI menu action or web wallpaper window |
