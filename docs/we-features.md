# Wallpaper Engine features in rust-lwpe

This list compares rust-lwpe with Wallpaper Engine 2.8.42 (its settings, its SceneScript API and the scenes in one Workshop library). It was last counted at v1.18.0.

On `main` (after volumetric lighting): 58 features, 54 done, 4 partly done and none missing, so 97% is done and 3% is still to do.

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
| SceneScript | partly | 578 of the 626 API members exist (by name; live renderer-wired additions include `ILightLayer` light and shadow uniforms with parent-transform resolution, `IParticleSystemInstance` `controlpoint0..7` and `controlpointangle0..7`, `IParticleSystem.emitParticles`, `IVideoTexture` playback/seek/rate/loop/ended callbacks, `IAnimationLayer` `rate`/`blend`/`visible`/`additive`/`play`/`pause`/`stop`, `ILayerBase` `sortorder`/`disablepropagation`/`getAttachment*`, and `thisScene.clearenabled` when offscreen without standard bloom/MSAA, alongside earlier model/camera/media/text/sound/timeline/tween APIs; `CursorEvent.hitBox`, `duplicateLayer` GPU cloning, scene fog/wind/gravity, `IMaterial` live render-state mutation, `executeMaterialFunction`, spatial sound, extended text style shaders, sprites, `pathfollow`, and state-machine `requestTarget` transitions stay JS-state/patch-only until their renderer subsystems exist; skeletal bone/blendshape and `editorDraw` APIs are not built) |
| Keyframe animation (timelines) | done | |
| Bloom (standard, and HDR at Post-processing Ultra) | done | |
| Camera shake and zoom | done | custom 3D `scene.json` cameras (`eye`/`center`/`up`, `nearz`/`farz`), WE's angled default 3D camera when `camera` is `null` (`[2, 2, 2]` looking at `[0, 0, 0]`, `nearz = 0.1`), and WE 3D shake math (`0x140199580`) match WE 2.9.23 on textured 3D scenes |
| Lights on image layers | done | |
| PBR mask maps (metallic, roughness, reflection, emissive) | done | |
| 3D models | done | static, animated (skinned), orthographic, and multi-mesh `.mdl` models (all 26 WE vertex attributes across `MDLV0004`–`MDLV0026`) with per-submesh materials and skinned 3D shadow casting; renders material slot 0 and runs material scripts on the primary material only |
| Shadows | done | spot, point (6-face 2×3 atlas), and directional (3-cascade texel-snapped) shadows for static and skinned 3D models and skinned puppet image-layer casters (alpha-tested at 0.5 for puppets, depth-only for 3D models; plain image quads do not cast shadows in Wallpaper Engine). Shadows of skinned 3D models have not been compared with Wallpaper Engine yet |
| Light cookies | done | one spot light per scene projects its texture, the limit in Wallpaper Engine's editor; `cookie/flashlight1` stands in for a missing one |
| Lit particles | done | `genericparticle` and `genericropeparticle` receive scene lights (`LIGHTING`, `AMBIENTLIGHTING`, `DOUBLESIDEDLIGHTING`, `NORMALMAP`, shadows on slot 4, light cookies on slot 5, and refraction); soft-blending depth fade is not built |
| Perspective image layers | done | |
| Light-shaft layers (`shape` layers) | done | |
| Camera paths and camera fade | done | `camera.paths`, `general.camerafade`, camera layers with `path` files (`loop`, `mirror`, `single`, `timeofday`), `globalanimations` shared clocks, path `events` firing `animationEvent`, camera-layer animation by script or timeline, turning a 2D view, queue options, and the `ICamera`/`ICameraPath`/`cameraEvent` SceneScript API (`random` path start option is not built) |
| Soft shadows (PCSS) | done | five shadow quality levels (`disabled`, `low`, `medium`, `high`, `ultra`) and optional `pcss` percentage-closer soft shadows at High and Ultra (Settings > Shadows and Soft shadows (PCSS)); falls back to the fixed shadow filter when a custom shader uses all ten texture slots or a toon shading gradient |
| Ambient occlusion (SSAO) | done | shared 3D depth prepass (`_rt_FullDepthBuffer` with MSAA sample-0 resolve), Ultra world-space octahedral normal prepass (`_rt_SSAONormals`), half-res horizon SSAO and depth-aware blur (`_rt_SSAORaw`, `_rt_SSAO`), `SCENESSAO`/`RECEIVESSAO` forward integration, and **Settings > Ambient occlusion (SSAO)** (`disabled`, `medium`, `high`, `ultra`); a surface with holes that also has an effect or blends softly against the scene depth is missing from the depth buffer, so it gets no occlusion of its own; has not been compared side-by-side with Wallpaper Engine yet |
| Volumetric lighting | done | the glow of point, spot, cookie and directional lights with `castvolumetrics`, with shadow shafts, at Wallpaper Engine's five levels (**Settings > Volumetric lighting**); scripts can change a light's `density`, `volumetricsscattering`, `volumetricsexponent`, `distance` and `castvolumetrics`; scene fog does not fade the glow; has not been compared side-by-side with Wallpaper Engine yet |
| Reflections | done | `_rt_MipMappedFrameBuffer` (full mip chain and `g_Texture*MipMapInfo`), `_rt_Reflection` planar mirror, `REFLECTION` combo and **Settings > Reflections** toggle; reflective skinned puppets with post-effects use scratch-space UVs, and reflections have not been compared with Wallpaper Engine yet |
| HDR output to the screen | partly | HDR10 ST.2084 PQ swapchain output (`VK_COLOR_SPACE_HDR10_ST2084_EXT`, `A2B10G10R10_UNORM_PACK32` with FP16 fallback, `VK_EXT_hdr_metadata`), read-only `wp-color-management-v1` output queries, linear-light HDR fades and PQ-aware transitions, **Settings > Display HDR**, and automatic Ultra SDR fallback; end-to-end output on a live HDR Wayland compositor has not been verified yet |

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
| Application rules | done | `play`/`mute`/`pause`/`stop`/`loadwallpaper`/`loadplaylist`/`loadprofile` matching window `app_id` (`running`, `focused`, `maximized`, `fullscreen`, including unfocused `maximized`/`fullscreen` while keeping global rules focus-gated), uncorked unmuted `pactl` stream names (`audio`, works without a window, 3 s hold, skips `parec` when global audio is `play`; `play` exempts that app from the global `audio` rule), and non-window processes via Linux `/proc` (`running`, polled every 2 s only when configured, excluding kernel threads, zombies, and `rust-lwpe`'s own process tree) |
| Multiple monitors (own wallpaper, duplicate, extend) | done | |
| Monitor splits | partly | equal `cols×rows` grid splits (`1..=4` per axis) and arbitrary nested horizontal/vertical split lines (CLI `split`, profiles, GUI line editor), including single-cell, duplicated, and rectangular same-monitor extended web wallpapers alongside scenes and videos (each mirror shows the full page at its own size); no non-rectangular spans or cross-monitor extended web spans |
| More display actions (mute one display, copy, swap, flip a clone) | done | |
| Profiles | done | |
| Local presets | done | |
| Hotkeys | partly | compositor key bindings via CLI (`play`, `playlist`, `profile`, `stop`, `pause`, `mute`, `recording`, `next`) plus built-in **Settings > Hotkeys** using `org.freedesktop.portal.GlobalShortcuts` (verified against a mock portal; end-to-end activation on a live desktop compositor is not verified yet, and Hyprland requires binding `global, rust-lwpe:<id>` in config) |
| Tray menu | done | `StatusNotifierItem` and `com.canonical.dbusmenu` inside `rust-lwpe daemon` (`Change Wallpaper`, `Settings`, `Pause`/`Unpause`, `Mute`/`Unmute`, `Next Wallpaper`, `Recent Wallpapers` with `Clear list`, `Saved Playlists`, `Saved Profiles`, `Quit`), toggled by `show_tray_icon` in Settings |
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
