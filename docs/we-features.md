# Wallpaper Engine features in rust-lwpe

This list compares rust-lwpe with Wallpaper Engine 2.8.42 (its settings, its SceneScript API and the scenes in one Workshop library). It was last counted after v1.16.0.

After v1.16.0: 58 features, 44 done, 6 partly done and 8 missing, so 81% is done and 19% is still to do. Most of the missing features are app settings; the scene features that installed wallpapers use are mostly done.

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
| SceneScript | partly | 446 of the 626 API members exist (by name; includes `createModelData`, `applyData`, `replaceData`, `destroyModelData`, `registerAsset`, `createLayer` model layers, `destroyLayer`, `sortLayer`, `getEffectCount`/`getEffect(index)`, `IComponent.destroy`, `setParent`, `getMaterial`, `getMaterialCount`, `engine.animate`, layer lookup/transform/look-at helpers, `setMaterialProperty`, `resizeScreen` including 2D scenes, `mediaStatusChanged`, complete `MediaPropertiesEvent` `11/11` and `MediaThumbnailEvent` `6/6`, text layout such as `pointsize`, `anchor`, `maxwidth` and `backgroundcolor`, sound `playbackmode`/`mintime`/`maxtime`, image `alignment`, and mid-line `export`/`import`; some interfaces still lack runtime objects) |
| Keyframe animation (timelines) | done | |
| Bloom (standard, and HDR at Post-processing Ultra) | done | |
| Camera shake and zoom | partly | custom 3D `scene.json` cameras (`eye`/`center`/`up`, `nearz`/`farz`) and WE 3D shake math (`0x140199580`) are built; synthetic 3D shake shifted geometry (not yet checked side-by-side in WE), and non-ortho scenes without a valid camera keep the pixel-distance fallback |
| Lights on image layers | done | |
| PBR mask maps (metallic, roughness, reflection, emissive) | done | |
| 3D models | partly | static, animated (skinned), and orthographic 3D meshes (`vflags = 0xf`, `0x180_000f`, plus `MDLV0004` format `9` pos+UV); multi-mesh `.mdl` and skinned 3D model shadow casting not built |
| Shadows | done | spot, point (6-face 2×3 atlas), and directional (3-cascade texel-snapped) shadows for 3D model and skinned puppet image-layer casters (alpha-tested at 0.5, matching Wallpaper Engine 2.9.23; plain image quads do not cast shadows in Wallpaper Engine) |
| Light cookies | done | one spot light per scene projects its texture, the limit in Wallpaper Engine's editor; `cookie/flashlight1` stands in for a missing one |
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
| Monitor splits | partly | equal `cols×rows` grid splits (1..=4 per axis), including single-cell, duplicated, and rectangular same-monitor extended web wallpapers alongside scenes and videos (each mirror shows the full page at its own size); no arbitrary split lines, non-rectangular spans, or cross-monitor extended web spans |
| More display actions (mute one display, copy, swap, flip a clone) | done | |
| Profiles | done | |
| Local presets | done | |
| Hotkeys | partly | compositor key bindings via CLI (`play`, `playlist`, `profile`, `stop`, `pause`, `mute`, `recording`, `next`); no built-in global grab |
| Tray menu | missing | |
| Start at login | done | |
| FPS limit | done | |
| Now playing (media integration) | done | |
| Media blocklist | done | |
| Texture resolution | done | |
| Anti-aliasing (MSAA) | done | |
| Audio recording settings | done | |
| Audio output device | done | routes scene, video and custom sound via `pacat --device=<sink>` and passes both `PULSE_SINK` and `PIPEWIRE_NODE` to the web helper (covering `pulsesink`, `pipewire-pulse`, and native `pipewiresink`) |
| Process priority | done | |
| Pause when GPU memory runs out | done | unloads active wallpapers' GPU resources, pictures, web helpers and sound on exhaustion with hysteresis, anti-oscillation backoff, and one-shot `notify-send` alert; reloads on recovery |
| Play in a window | done | |
