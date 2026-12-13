# Building

- Decide by Wallpaper Engine parity first, then least RAM, then least compute. If those do not settle it, ask the maintainer.
- Match what Wallpaper Engine does, checked in Wallpaper Engine itself (its UI strings, `wallpaper64.exe`, scene and project files, or a run of it). Do not guess its behaviour.
- Fixes are global. Never special-case one wallpaper.
- Build what Wallpaper Engine does and what real wallpapers need. No speculative options or abstractions.
- Finish what you start. A known limit is fixed now, or it is a Wallpaper Engine gap recorded in `docs/we-features.md` (see [feature-list.md](feature-list.md)). No `shortcut:` or `TODO` comments as a way of leaving work undone; if something cannot be finished, stop and say so.
- Write the failing test first, then the fix or feature.
- Workshop files are untrusted input: check lengths, counts and paths before using them.
- Out of scope: Wallpaper Engine's Take screenshot and its wallpaper and lock-screen image.
