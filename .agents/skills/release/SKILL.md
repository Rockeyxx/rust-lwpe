---
name: release
description: Cut a rust-lwpe release (version PR, tag, AppImage, GitHub release) and verify the published download. Use only when the maintainer asks for a release.
---

# Release

1. **Version PR.** Set `version` in `gui/Cargo.toml` (and `Cargo.lock`), title `chore: desktop app X.Y.Z`. At X.Y.0 the same PR updates README.md and recounts `docs/we-features.md` ([feature-recount](../feature-recount/SKILL.md)). Merge it.
2. **Tag** the merge commit `vX.Y.Z` and push the tag.
3. **Build** the AppImage from a clean worktree of the tag in the Debian 12 container, so it runs on glibc 2.35 and newer:
   ```sh
   podman build -t rust-lwpe-appimage -f contrib/appimage.Containerfile contrib
   podman run --rm -v "$PWD":/src -w /src rust-lwpe-appimage sh contrib/build-appimage.sh
   (cd target && sha256sum rust-lwpe-x86_64.AppImage > rust-lwpe-x86_64.AppImage.sha256)
   ```
4. **Notes.** What changed for users, by area (Scenes, Scripts, App, Fixes), the install steps and runtime packages, and the SHA-256. Name wallpapers by Workshop id.
5. **Publish:** `gh release create vX.Y.Z target/rust-lwpe-x86_64.AppImage target/rust-lwpe-x86_64.AppImage.sha256 --notes-file <notes>`.
6. **Verify the download**, not the local build: download both assets from the release into an empty directory, run `sha256sum -c`, extract the AppImage (`--appimage-extract`), and in a [headless check](../headless-check/SKILL.md) play a scene, a video and a web wallpaper; then start the app (the AppImage with no arguments). The release is done only when all pass; say so in the report.
