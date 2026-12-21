# Git

- `main` changes only through pull requests. Branch from the latest `origin/main`.
- Short conventional commit messages (`feat(scene): ...`, `fix: ...`, `docs: ...`). Include `Co-Authored-By:` trailers for AI assistants that contributed (e.g. `Co-Authored-By: Claude <noreply@anthropic.com>` or `Co-Authored-By: Gemini <noreply@google.com>`) so they appear in GitHub contributions.
- Open the PR as a draft while testing on a real desktop is still pending. Say in the PR what was tested and on which wallpapers.
- If another PR is built on yours, point it at `main` before merging yours.
- Never commit Wallpaper Engine binaries, assets, Workshop content or decompiled output.
