# Particle systems

Read and simulated on the CPU by `src/particles.rs`. Positions are in the system's local space; the object's origin, rotation and scale are applied by the renderer. Each particle is one instanced quad.

## System keys

| Key | Meaning |
|---|---|
| `maxcount` | particle cap (multiplied by the instance `count` override) |
| `starttime` | seconds simulated before the first frame (capped at 30) |
| `material` | material JSON; texture 0 is the sprite |
| `children[].name` | further systems drawn with the same transform |
| `sequencemultiplier` | how many times an animated sprite sheet loops over a lifetime |
| `emitter[]`, `initializer[]`, `operator[]`, `renderer[]` | blocks below |

## Blocks rust-lwpe simulates

| Block | Keys used |
|---|---|
| emitter `boxrandom` | `origin`, `distancemin`, `distancemax`, `rate`, `instantaneous` |
| emitter `sphererandom` | `origin`, `distancemin`, `distancemax`, `directions`, `rate`, `instantaneous` |
| `lifetimerandom`, `sizerandom`, `alpharandom` | `min`, `max` |
| `velocityrandom`, `rotationrandom`, `angularvelocityrandom` | `min`, `max` (vectors; z is used for rotation) |
| `colorrandom` | `min`, `max` in 0 to 255 |
| `turbulentvelocityrandom` | `speedmin`, `speedmax` (random direction) |
| `movement` | `gravity`, `drag` |
| `angularmovement` | `force`, `drag` |
| `alphafade` | `fadeintime`, `fadeouttime` (fractions of the lifetime) |
| `alphachange`, `sizechange` | `starttime`, `endtime`, `startvalue`, `endvalue` |
| `oscillatealpha`, `oscillatesize` | `frequencymin/max`, `scalemin/max` |
| `oscillateposition` | `frequencymin/max`, `scalemax` |
| renderer `sprite` | quad per particle |

Instance overrides on the scene object (`instanceoverride`): `speed`, `size`, `lifetime`, `alpha` and `colorn` multiply each particle as it spawns; `color` replaces. `rate` scales the simulation clock, so particles also move and age faster, but not the `starttime` warm-up. `count` multiplies the emission rate; `maxcount` and `instantaneous` emitters ignore it. Scripts and keyframe timelines on these values, and `thisLayer.instance` in SceneScript, change them while running: `rate` and `count` act at once, the others on particles spawned from then on. Checked in Wallpaper Engine 2.9.23.

Defaults (lifetime 1 s, size 20, white, alpha 1) and the block meanings above are written from the keys in the user's library and the reference's `ObjectParser.cpp` key list. They are approximations: on 1998201410 rust-lwpe shows more leaves than the reference; the cause is not identified yet.

## Not simulated yet

Blocks not listed above are skipped and named once in the log. Seen in the library: `controlpointattract`, `turbulence`, `spritetrail`, `ropetrail`. Materials with refraction are skipped (see `scene.md`).
