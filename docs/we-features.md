# Wallpaper Engine features in rust-lwpe

This list compares rust-lwpe with Wallpaper Engine 2.8.42 (its settings, its SceneScript API and the scenes in one Workshop library). It was last counted after v1.6.0.

After v1.6.1 (plus Perspective image layers and Text layer `blockalign`): 58 features, 25 done, 9 partly done and 24 missing, so 51% is done and 49% is still to do. Most of the missing features are app settings; the scene features that installed wallpapers use are mostly done.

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
| Keyframe animation (timelines) | partly | `visible` timelines, particle timelines |
| Bloom | partly | HDR bloom (Post-processing Ultra) |
| Camera shake and zoom | partly | shake in 3D scenes |
| Lights on image layers | partly | the old cluster lights of `genericimage2` and `genericimage3` |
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

Not yet traced to a feature: in 3437487219 the unlit night side of Earth is dimmer than Wallpaper Engine's (`[1,1,1]..[1,1,4]` vs `[1,2,7]..[9,11,13]` with layers 80 and 114 hidden), and the rim arc sits 3–11 px left of Wallpaper Engine's. (The "Planet sky" blend-32 double-tint bug was fixed in `effectpassthrough`.)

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
| Library with previews and search | partly | filters by resolution, genre and age rating; sorting |
| Playlists | partly | presets per entry, day of week, day and night, change at login or when a video ends, change while paused, transitions |
| Playback rules (focused, maximized, fullscreen, audio, battery) | done | |
| Display asleep rule | missing | |
| Application rules | missing | |
| Multiple monitors (own wallpaper, duplicate, extend) | done | |
| Monitor splits | missing | |
| More display actions (mute one display, copy, swap, flip a clone) | missing | |
| Profiles | missing | |
| Local presets | missing | |
| Hotkeys | missing | |
| Tray menu | missing | |
| Start at login | done | |
| FPS limit | done | |
| Now playing (media integration) | done | |
| Media blocklist | missing | |
| Texture resolution | missing | |
| Anti-aliasing (MSAA) | missing | |
| Audio recording settings | missing | |
| Audio output device | missing | |
| Process priority | missing | |
| Pause when GPU memory runs out | missing | |
| Play in a window | missing | |
