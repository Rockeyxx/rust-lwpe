# Measurements

All numbers were taken on 2026-12-08 on the development laptop: AMD Radeon Vega (Renoir, RADV) integrated GPU, NVIDIA RTX 3050 Mobile, 1920 x 1080 output, kernel 7.3.6. Reference engine: linux-wallpaperengine `r627.b016d7d1`.

## Method

- Both engines ran inside a headless sway compositor on the integrated GPU's render node (`WLR_BACKENDS=headless`, `WLR_RENDER_DRM_DEVICE` = the AMD node), never on the desktop output.
- `tools/baseline.py` starts each Workshop item for 20 s, samples `/proc/<pid>/status` (`VmHWM`) and `smaps_rollup` (`Private_Dirty`) every 0.5 s, reads GPU engine time from the DRM fdinfo of the process, and takes a `grim` screenshot at 15 s.
- To check a change for regressions, run `tools/baseline.py` twice with `--engine "<binary> run {id} --output {output}"`, once with a `main` build and once with the change, then run `tools/compare.py OLD_DIR NEW_DIR`, or both steps with `tools/check.sh`. Builds run on a test clock (`RUST_LWPE_TEST_TIME`) that holds a fixed frame, so wallpapers that hold still compare pixel for pixel; live ones (video, web, clocks) by a mean pixel difference over 6 of 255 on a 64 x 36 thumbnail. It lists items whose screenshot changed, that stopped running, gained log issues or grew in settled memory, exits 1 if any did, and writes a crop of the changed area (preview, old, new) per flagged item. `python3 tools/test_compare.py` checks the comparison itself.
- Reference engine ran with `--silent --fps 16 --disable-mouse --disable-parallax`; `rust-lwpe` ran at its default `--fps 30` (nearly double the reference frame rate). Both render without audio output or mouse parallax.
- "Peak RSS" is the highest `VmHWM`, so it includes the load phase. "`Private_Dirty`" is memory only the main process uses (`tree` sums child helper processes such as `ffmpeg` or `rust-lwpe-web` + WebKit). "GPU %" is engine busy time over the run on the AMD GPU.
- "Image RMSE" is the root-mean-square pixel difference across normalized `[0..1]` RGB pixels between the two 15 s screenshots resized to 480 x 270 (0 = identical). Animated content shifts between captures, so small non-zero values are expected even when frames match.

## Floor (step 2)

`rust-lwpe spike` opens the background layer and clears it once.

| Setup | RSS | `Private_Dirty` |
|---|---|---|
| All Vulkan drivers and implicit layers (MangoHud present) | 121.4 MB | 41.1 MB |
| All drivers, implicit layers off | 82.6 MB | 14.4 MB |
| AMD driver only, implicit layers off | 31.3 MB | 4.2 MB |

The third row is now the default (see `decisions.md`). The largest private items were `libLLVM` (1.4 MB), the heap (0.9 MB) and the RADV driver (0.4 MB).

## Reference memory breakdown (step 1)

Heap attribution came from an `LD_PRELOAD` tracker (`tools/memtrack/`) that records live bytes per allocation call stack; `smaps` came from plain runs without the tracker.

| | 1998201410 (Last of Us) | 2955378002 (Persona 5 4K) |
|---|---|---|
| RSS | 226 MB | 989 MB |
| `Private_Dirty` | 70 MB | 737 MB |
| `[heap]` private | 23.0 MiB | 502.7 MiB |
| anonymous mappings private | 18.8 MiB | 172.2 MiB |
| `libcef.so` private | 10.8 MiB | 10.8 MiB |
| Live heap from `TextureParser::parseMipmap` | 4.4 MiB | 232.2 MiB |
| Live heap from shader preprocessing (`ShaderUnit::*`) | 0.6 MiB | 33.0 MiB |
| Live heap under `libcuda` | not seen | 21.6 MiB |

The texture parser's buffers stay alive because `CTexture` keeps the parsed `Texture` (every mip's compressed and decompressed bytes) for the texture's lifetime after `glTexImage2D`. This is the saving that scales with texture size, and rust-lwpe drops those bytes after upload. The reference also maps CUDA through its video stack for a scene that plays no video.

## Library comparison (step 0 reference vs final `rust-lwpe`)

| ID | Type | Reference | Ref peak RSS MB | Ref peak `Private_Dirty` MB | Ref GPU % | rust-lwpe | rust peak RSS MB | rust peak `Private_Dirty` MB | rust GPU % | Image RMSE |
|---|---|---|---|---|---|---|---|---|---|---|
| 1704451349 | ? | exit 1 | - | - | - | exit 1 | - | - | - | no ref frame |
| 1729449664 | video | runs | 502.8 | 148.3 | 3.5 | runs | 39.1 | 11.5 (tree 89.8) | 3.9 | 0.0069 |
| 1902502381 | scene | runs | 238.0 | 81.5 | 3.6 | runs | 44.9 | 6.2 | 6.4 | 0.0033 |
| 1998201410 | scene | runs | 230.5 | 68.5 | 4.1 | runs | 54.9 | 6.7 | 6.3 | 0.0938 |
| 2018219181 | scene | runs | 223.9 | 68.2 | 3.1 | runs | 48.1 | 6.7 | 5.2 | 0.0016 |
| 2112594469 | scene | runs | 248.0 | 90.7 | 7.1 | runs | 47.3 | 19.2 | 12.4 | 0.0733 |
| 2325500626 | scene | runs | 254.2 | 99.6 | 2.2 | runs | 66.9 | 4.6 | 4.6 | 0.0978 |
| 2513373989 | scene | runs | 241.6 | 84.8 | 11.3 | runs | 61.7 | 19.3 | 17.2 | 0.0393 |
| 2780316434 | scene | runs | 252.0 | 92.8 | 14.2 | runs | 94.4 | 22.6 | 20.7 | 0.0393 |
| 2803765926 | scene | runs | 478.5 | 323.4 | 1.7 | runs | 291.2 | 5.0 (tree 31.8) | 4.1 | 0.0595 |
| 2818536820 | scene | runs | 237.7 | 71.9 | 3.1 | runs | 45.0 | 6.4 | 6.6 | 0.0389 |
| 2832821640 | scene | runs | 1547.7 | 1399.3 | 3.5 | runs | 332.3 | 293.2 (tree 293.3) | 6.2 | 0.0743 |
| 2946502656 | video | runs | 545.2 | 168.0 | 3.7 | runs | 44.5 | 16.9 (tree 158.5) | 4.4 | 0.0354 |
| 2955378002 | scene | runs | 1042.7 | 718.7 | 9.9 | runs | 104.9 | 46.7 | 52.1 | 0.4736 (ref black) |
| 3172783821 | video | runs | 536.4 | 162.0 | 4.4 | runs | 44.4 | 16.9 (tree 137.0) | 4.3 | 0.0206 |
| 3367563743 | scene | runs | 1295.6 | 1125.9 | 4.4 | runs | 343.7 | 50.1 | 4.8 | 0.0645 |
| 3451208575 | scene | runs | 260.0 | 102.4 | 8.9 | runs | 70.7 | 21.2 | 20.5 | 0.1448 |
| 3596939955 | scene | runs | 233.7 | 71.1 | 5.8 | runs | 65.6 | 5.1 | 6.5 | 0.0051 |
| 3653696043 | video | runs | 440.3 | 114.5 | 3.4 | runs | 34.1 | 6.5 (tree 52.1) | 3.7 | 0.0550 |
| 3690278748 | scene | runs | 277.1 | 83.9 | 9.3 | runs | 108.9 | 7.0 | 9.2 | 0.0152 |
| 3701356561 | scene | runs | 259.7 | 102.3 | 25.4 | runs | 48.4 | 11.8 | 21.4 | 0.0359 |
| 3740847613 | scene | exit -6 | - | - | - | runs | 96.1 | 14.5 | 32.9 | no ref frame |
| 3803482159 | scene | exit -6 | 92.8 | 28.0 | - | runs | 152.9 | 6.6 | 20.5 | no ref frame |
| 921617616 | web | exit -5 | - | - | - | runs | 32.7 | 5.3 (tree 192.5) | 0.0 | no ref frame |

After that 24-item `run` capture, `wl::Layer::show` was added to re-configure the layer surface when leaving a web wallpaper in daemon mode (`scene` -> `video` -> `web` -> `scene` -> `stop` -> `quit`), verified in isolated headless sway (exit 0, 20.1 MB `Private_Dirty`, 50.0 MB RSS).

### What the numbers show

- Playable library coverage: `rust-lwpe` keeps all 23 valid wallpapers running (18 scenes, 4 videos, 1 web) with zero shader, effect, script, or puppet errors. Item `1704451349` exits 1 in both engines because its `project.json` lacks a valid `type`.
- Scenes that crash or fail in the reference: `3740847613`, `3803482159` (`SIGABRT` JSON type errors in reference), and `921617616` (`SIGTRAP` in CEF) render cleanly in `rust-lwpe`. `2955378002` (Persona 5 4K, 783 layers) renders solid black at 15 s in the reference while using 718.7 MB `Private_Dirty`, whereas `rust-lwpe` renders all sky, weather, dialogue, puppet, and clock layers at 46.7 MB `Private_Dirty` and 104.9 MB RSS.
- `Private_Dirty` per scene: reference 68.2 to 1399.3 MB (median around 91 MB); `rust-lwpe` 4.6 to 50.1 MB across 17 of 18 scenes, and 293.2 MB peak for `2832821640` during its five 8192 x 8192 atlas uploads (versus 1399.3 MB in the reference).
- `Private_Dirty` per video (full process tree including `ffmpeg`): `52.1` to `158.5 MB` against `114.5` to `168.0 MB` in the reference, with zero FFmpeg libraries linked into `rust-lwpe`.
- Visual parity: `3451208575` places the clock and quote upright in the top sky per the Workshop preview (the reference flips text Y), and `2112594469`, `2513373989`, `2818536820`, `3596939955`, `3701356561` match their full effect chains, water reflections, and live clocks cleanly.

### Remaining visual differences

- `1998201410` and `2325500626`: particle phase and spritesheet cycle offsets differ at arbitrary `t = 15 s` snapshots (`0.0938` and `0.0978` RMSE).
- `2955378002`: its media-player widget displays a static default `5:58` label because MPRIS/media playback metadata is not bridged to scripts.
- Scene `sound` tracks stay muted with `not drawn yet` log notes.
