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
| Text | `text` | listed as not drawn |
| Sound | `sound` | listed as not played |
| Light | `light` | listed as not drawn |
| Model | `model` | listed as not drawn |

### Image keys

`size` (falls back to the model's `width`/`height`, then the texture's size), `alpha`, `color`, `alignment`, `effects` (counted, not applied yet).

Model JSON: `material`, `fullscreen` (layer fills the scene), `puppet` (noted, not animated yet), `width`, `height`.

## Materials

`passes[0]` is used: `shader`, `blending` (`translucent`, `additive`, `normal`/`disabled` = opaque), `textures[0]`, and `combos.REFRACT`.

A texture name maps to `materials/<name>.tex`. Layers whose shader is `flat` have no texture and are drawn with `util/white` from WE's assets, tinted by the layer colour. Materials with `REFRACT` set are skipped for now, since drawing their normal-map sprite as colour produced white blobs (seen on 3701356561).

Every other shader is currently drawn as a plain textured quad. Translating WE's own shaders to SPIR-V is the next renderer step.
