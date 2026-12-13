# Feature list

`docs/we-features.md` lists Wallpaper Engine's features and whether rust-lwpe has them. A change that builds a feature updates its row and the count in the same PR. A Wallpaper Engine feature found along the way is added once the build is done, only when all of these hold:

- **Real:** confirmed in Wallpaper Engine itself (its UI or locale strings, `wallpaper64.exe`, a scene or project file, or a run of it). Never from a guess, a single preview image, or what it "probably" does.
- **A feature, not a symptom:** a difference whose cause is unknown goes in the note under the table, not as a row, until the cause is found.
- **Generic:** something any wallpaper can use, named as Wallpaper Engine names it. Never a row for one wallpaper's quirk.
- **Not padded:** one row per thing a user can see or set. No sub-rows or internals to raise the count.
- **Status from what is verified:** done or partly only when built, tested and merged; otherwise missing.

Recount with [skills/feature-recount](../skills/feature-recount/SKILL.md).
