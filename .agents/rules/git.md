# Git

- `main` changes only through pull requests. Branch from the latest `origin/main`.
- Short conventional commit messages (`feat(scene): ...`, `fix: ...`, `docs: ...`). Include `Co-Authored-By:` trailers for AI assistants that contributed (e.g. `Co-Authored-By: Claude <noreply@anthropic.com>` or `Co-Authored-By: Gemini <noreply@google.com>`) so they appear in GitHub contributions.
- Open the PR as a draft while testing on a real desktop is still pending. Say in the PR what was tested and on which wallpapers.
- Finish the loop: work a feature until it is done, tested ([testing.md](testing.md)), marked ready, and merged into `main`. Do not leave finished work parked as an open PR unless blocked or waiting on a maintainer decision.
- Before merging: required tests and checks pass (for rendering changes, compare with `main` in headless sway first), there are no conflicts, and any PR built on yours is repointed at `main`.
- Releases are separate from merging and happen only when the maintainer asks; see [releases.md](releases.md).
- Never commit Wallpaper Engine binaries, assets, Workshop content or decompiled output.
