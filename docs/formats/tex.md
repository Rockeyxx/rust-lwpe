# `.tex` texture format

Read by `src/tex.rs`, uploaded by `src/render.rs`.

## Layout

Integers are little-endian `u32`, floats are `f32`. Magic strings are 8 ASCII bytes plus a NUL (9 bytes).

| Field | Type | Meaning |
|---|---|---|
| magic | 9 bytes | `TEXV0005` |
| magic | 9 bytes | `TEXI0001` |
| format | u32 | 0 RGBA8888, 4 DXT5, 6 DXT3, 7 DXT1, 8 RG88, 9 R8 (others exist, see below) |
| flags | u32 | 1 no interpolation, 2 clamp UVs, 4 animated (GIF), 8 clamp to border, 32 video |
| texture width, height | u32, u32 | size of the stored image (often a power of two) |
| image width, height | u32, u32 | size of the useful picture inside it |
| unknown | u32 | skipped |
| container | 9 bytes | `TEXB0001` to `TEXB0004` |
| image count | u32 | number of images (more than 1 for animated atlases) |
| fif | i32 | `TEXB0003`/`0004` only: FreeImage format of embedded files, -1 for raw texels |
| extended mips | u32 | `TEXB0004` only: non-zero means each mip starts with extra editor data |

Then, for each image: `u32` mip count, then for each mip:

| Field | Type | Present in |
|---|---|---|
| two u32, a NUL-terminated JSON string, one u32 | editor data, skipped | `TEXB0004` with the extended-mips field non-zero |
| width, height | u32, u32 | all |
| lz4 flag, uncompressed size | u32, u32 | `TEXB0002` and later |
| stored size | u32 | all |
| bytes | `stored size` bytes | LZ4 block data when the flag is 1, otherwise raw |

When `fif` is 0 or more, each mip's bytes are a whole image file (JPEG is 2, PNG is 13).

When the video flag (32) is set, mip 0 holds a whole MP4 file, stored uncompressed, in both `TEXB0003` and `TEXB0004`. The extended-mips field does not mark video: in 3648491942's `materials/1月18日.tex` (`TEXB0004`, 7680x2160 H.264) it is 0, and 2955378002's `materials/238322824.tex` uses `TEXB0003`. The scene layer that uses it is an ordinary image layer.

If the animated flag (4) is set, an animation block follows: magic `TEXS0001`, `0002` or `0003`, a `u32` frame count, for `TEXS0003` two more `u32` (atlas width and height), then per frame: `u32` image index, `f32` duration in seconds, then x, y, width, (unused), (unused), height. `TEXS0001` stores those six as `u32`, later versions as `f32`.

## Formats in the user's library

`rust-lwpe inspect` parsed all 345 `.tex` files in the 17 scene packages with no error:

| Format | fif | Count |
|---|---|---|
| DXT5 | -1 | 214 |
| R8 | -1 | 54 |
| RGBA8888 (embedded PNG) | 13 | 35 |
| RGBA8888 | -1 | 26 |
| DXT1 | -1 | 8 |
| RGBA8888 (embedded JPEG) | 2 | 5 |
| RG88 | -1 | 3 |

## How rust-lwpe uploads them

| Format | Vulkan format | View swizzle |
|---|---|---|
| RGBA8888, embedded PNG/JPEG (decoded) | `R8G8B8A8_UNORM` | none |
| DXT1 / DXT3 / DXT5 | `BC1_RGBA` / `BC2` / `BC3` `_UNORM_BLOCK` | none |
| RG88 | `R8G8_UNORM` | `r r r g` |
| R8 | `R8_UNORM` | `1 1 1 r` |

The RG88 and R8 swizzles come from `ConvertTexture0Format` in Wallpaper Engine's own `assets/shaders/common_fragment.h`.

UVs are scaled by `image size / texture size` so padding is never sampled. Animated textures use the frame rectangles instead.

Each image is parsed, uploaded to `DEVICE_LOCAL` memory and dropped before the next image is decoded. The staging buffer is written in place and freed after the copy.

## Confirmed by

- Reference parser: `TextureParser.cpp` and `Texture.h` at commit `b016d7d1`.
- Unit tests in `src/tex.rs` (raw and LZ4 mips, overrun rejection).
- On-screen output compared with the reference (see `docs/measurements.md`).

## Not handled yet

Formats 1, 2, 10 to 15 (RGB888, RGB565, float, BC7, 10-bit) are refused with a message. None appear in the user's library.
