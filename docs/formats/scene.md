# Scene description (`scene.json`, models, materials)

Read by `src/scene.rs`. Files are looked up in the package first, then in the wallpaper folder, then in Wallpaper Engine's `assets/` folder. Paths containing `..` are refused.

## Values

- Vectors are strings of space-separated numbers: `"960.000 540.000 0.000"`. A plain number is broadcast to every component.
- Any property can be bound to a user setting: `{"user": "showclock", "value": true}`. rust-lwpe uses `value`. A string where a number is expected is parsed as a number, not treated as fatal: two items in the library (3740847613, 3803482159) abort the reference with `type must be number, but is string` and load in rust-lwpe.

## `scene.json`

| Key | Used for |
|---|---|
| `general.orthogonalprojection.width/height` | scene size in pixels (default 1920 x 1080) |
| `general.clearcolor`, `general.clearenabled` | background colour |
| `objects[]` | layers, drawn in file order |

Scene coordinates are pixels, y up, origin at the bottom-left. When scene and output have the same orientation the scene covers the output (cropping); when one is portrait and the other landscape it is fitted. This matches the reference's default scaling (`WallpaperState::updateTextureUVs<DefaultUVs>`), checked on the portrait scene 2818536820.

## Objects

Common keys: `id`, `name`, `visible`, `origin`, `scale`, `angles` (z is the rotation in radians), `parent`.

A child's transform folds onto its parent's: origin offset scaled by the parent's scale and rotated by its angle, scales multiplied, angles added (same rule as the reference's `CImage::resolveTransform`).

| Object kind | Detected by | rust-lwpe |
|---|---|---|
| Image | `image` (a model JSON path) | drawn |
| Particle system | `particle` (a particle JSON path) | drawn, see `particles.md` |
| Text | `text` | drawn |
| Sound | `sound` | listed as not played |
| Light | `light` | listed as not drawn |
| Model | `model` | listed as not drawn |
| Shape | `shape` (`"quad"`) | drawn when `"quad"`, others skipped |

### Image keys

`size` (falls back to the model's `width`/`height`, then the texture's size), `alpha`, `color`, `alignment`, `perspective`, `effects` (counted, not applied yet).

Model JSON: `material`, `fullscreen` (layer fills the scene), `puppet` (noted, not animated yet), `width`, `height`.

### Perspective image layers (`"perspective": true`)

Confirmed in `wallpaper64.exe` (`0x1401791ec`, `0x1401ae680`, `0x140245f80`, `0x1402463e8`, `0x1402494a2`):

- Draws the scene pass through WE's perspective camera (`model_view_proj` using `perspectiveoverridefov`, defaulting to `95.0` in 2D scenes, keeping 2D zoom, shake, and parallax) with full 3D ZYX Euler rotation (`angles`) and local alignment offset applied after rotation.
- Intermediate effect passes stay in normalized quad space; scene passes honour material `depthtest`, `depthwrite`, and `cullmode`. Cursor hit-testing intersects the screen ray with the layer's 3D plane.

### Shape layers (`"shape": "quad"`)

Confirmed in `wallpaper64.exe` (`0x14019075e`, `0x14025fac0`, `0x14025ff50`, `0x140260190`, `0x140260790`) and `assets/effects/lightshafts/`:

- Layer size is always `[orthogonalprojection.height, orthogonalprojection.height]`.
- Reads standard layer transforms, `visible`, `alpha`, `brightness`, `color`, scripts/timelines and `effects`.
- No base image pass (`texture 0` unused): only the effect passes compile, with `DIRECTDRAW = 1` forced into every pass's combos (presets omit it). Any intermediate FBOs use `[scene.width / 2, scene.height / 2]`, and the final pass draws to the scene with `additive` blending (`SRC_ALPHA` + `ONE`, overriding the material's `normal` blend).
- Vertex positions and UVs come from shader/material/override `point0`–`point3` (`pos = [(p.x - 0.5) * size.x, (0.5 - p.y) * size.y, 0]`, `uv = p`, triangulated `[0, 1, 2, 0, 2, 3]`), falling back to a unit quad if any corner is missing.

### Camera layers (`"camera"`)

Read from `wallpaper64.exe` 2.9.23 (`0x14024fff0` parser, `0x140251b50` sampler, `0x140170f20` and `0x14017b7e0` view); not compared on screen with an authored file, since no installed scene has a camera layer:

- The layer key `path` names a JSON file with a `paths` list. Each entry has `id`, `name`, `visible`, `options`, `events` and the curves `eye`, `center` and `up` (`{"c0": [], "c1": [], "c2": []}`, one list per axis) plus `zoom` and `fov` (one list each). Keys have the same form as property animations.
- `options` has `fps`, `length` (frames), `mode` (`loop`, `mirror`, `single`, `timeofday`), `wraploop` and `rate`. Only a `single` path ends, so only then does the next path follow. `scope: "global"` with `globalanimation` shares a clock from the `globalanimations` list in `scene.json`.
- Curves are read at whole frames and blended linearly between two frames. An axis without keys keeps the value of the layer itself: its origin, a target 5 units ahead along its own -Z, and its own +Y.
- With a current path, the path zoom (1 without a track) and fov (50 without a track) replace those of the layer. In a 2D scene the zoom multiplies `general.zoom`, and the camera position pans the view.
- The camera fade belongs to the scene paths only (`camera.paths`, files with `duration` and `transforms`). Camera layers never fade.
- A 2D scene without `camera.paths` ignores `camera.eye` (`0x140179db6`).

### Text layers

Confirmed in `wallpaper64.exe` (`0x1401ad400`, `0x1401ad670`, `0x1401b0462`, `0x140484cc0`, `0x140484c40`):

- `systemfont_*` resolves to system fonts (`arial`, `calibri`, `cambria`, `comicsans`, `consolas`, `sansserif`, `segoe`, `verdana`); `wallpaper64.exe` falls back to `arial.ttf` when a font fails to load and searches `arial.ttf`, `seguiemj.ttf`, `arialuni.ttf`, `segoeui.ttf`, `fonts/TwemojiMozilla.ttf`, `seguisym.ttf`, `msyh.ttc`, `Malgun.ttf` per missing codepoint while keeping spaces and `U+200D` (ZWJ) sticky to the current run, then shapes runs with HarfBuzz.
- Because `wallpaper64.exe` passes logical runs straight to `hb_buffer_guess_segment_properties` without Unicode BiDi (verified in WE 2.9.23: mixed Arabic/Latin in one font reverses Latin words or breaks Arabic joining, and `limitwidth` wraps hang on RTL), `rust-lwpe` resolves per-codepoint fallback fonts lazily via fontconfig (`emoji:charset=` for emoji, `:charset=` for scripts) and WE `assets/fonts/` (`NotoSans-Regular.ttf`, `TwemojiMozilla.ttf`), reorders runs with UAX #9 BiDi (`unicode-bidi`), shapes with `rustybuzz`, wraps and truncates (`limitwidth`, `maxrows`, `limituseellipsis`) at cluster boundaries, and rasterizes outlines and color emoji (`COLR`/`CBDT`) with `swash`.
- `blockalign` (boolean, default `false`; bit `0x20` of `CText+0x594`, layout at `0x1401b21ee..0x1401b22d6`): when `limitwidth` is enabled, distributes `(maxwidth - line_width) / space_count` across `' '`, `'\t'`, and `'\r'` (mask `0x100002200`) and sets the line width to `maxwidth` on auto-wrapped lines only, excluding the final displayed row (including `limitrows`-truncated rows), hard-newline lines, and lines without spaces. Verified against WE 2.9.23 across `left`/`center`/`right`, `limitrows`, `limituseellipsis`, and hard newlines.

## Materials

`passes[0]` is used: `shader`, `blending` (`translucent`, `additive`, `normal`/`disabled` = opaque), `textures[0]`, and `combos.REFRACT`.

A texture name maps to `materials/<name>.tex`. Layers whose shader is `flat` have no texture and are drawn with `util/white` from WE's assets, tinted by the layer colour. Materials with `REFRACT` set are skipped for now, since drawing their normal-map sprite as colour produced white blobs (seen on 3701356561).

Every other shader is currently drawn as a plain textured quad. Translating WE's own shaders to SPIR-V is the next renderer step.
