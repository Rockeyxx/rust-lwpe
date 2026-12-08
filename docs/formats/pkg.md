# `scene.pkg` package format

A scene wallpaper's files packed into one file. Read by `src/pkg.rs`.

## Layout

All integers are little-endian `u32`. A "sized string" is a `u32` byte length followed by that many bytes (UTF-8, no terminator).

| Field | Type | Meaning |
|---|---|---|
| version | sized string | `PKGV` plus four digits |
| count | u32 | number of files |
| entries | `count` times: sized string `name`, u32 `offset`, u32 `length` | file path inside the package, start of its bytes, byte count |
| data | bytes | file bodies; an entry's bytes start at `end of index + offset` |

Offsets are relative to the first byte after the index, not to the start of the file.

## Confirmed by

- Reference parser: `PackageParser.cpp` in linux-wallpaperengine at commit `b016d7d1`.
- `rust-lwpe inspect` read the index of all 17 scene packages in the user's library with no error. Versions seen: `PKGV0004`, `0006`, `0007`, `0012`, `0016`, `0017`, `0018`, `0021`, `0022`, `0023`, `0024`. The layout above held for every one.

## Notes

- The package name follows the project's scene file: `project.json` `"file": "gifscene.json"` goes with `gifscene.pkg` (item 2803765926). The default is `scene.json` in `scene.pkg`.
- rust-lwpe reads the index at load time and each file body on demand, so a 364 MB package costs only its index in memory.
- An entry that runs past the end of the file is rejected at open time.
