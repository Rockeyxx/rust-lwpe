#!/usr/bin/env python3
"""Compare two tools/baseline.py runs, for example a main build and a branch build,
or approved reference shots and a new build.

Lists items whose screenshot changed, that stopped running, gained log issues or
grew in memory. Items that held still on both sides (baseline.py's test clock)
compare pixel for pixel; live ones (video, web, clocks) by a fuzzy threshold.
For each flagged item it writes DIR/<id>.png: the Workshop preview, then old and
new cropped to the changed area. Look at those only, and only when flagged.

Usage:
  tools/compare.py OLD_DIR NEW_DIR [--out crops] [--threshold 6]
  tools/compare.py REF_DIR NEW_DIR --approve ID...   copy NEW's shots of ID into REF
Exits 1 when something is flagged.
"""
import argparse, json, shutil, sys
from pathlib import Path

from PIL import Image, ImageChops, ImageStat

from baseline import WORKSHOP

CELL = (480, 270)


def diff(a, b):
    small = lambda p: Image.open(p).convert("RGB").resize((64, 36))
    return sum(ImageStat.Stat(ImageChops.difference(small(a), small(b))).mean) / 3


def changed_box(a, b):
    """Bounding box (x0, y0, x1, y1) of the pixels that differ, or None when identical."""
    a, b = Image.open(a).convert("RGB"), Image.open(b).convert("RGB")
    if a.size != b.size:
        return (0, 0, *b.size)
    return ImageChops.difference(a, b).convert("L").point(lambda v: 255 if v > 2 else 0).getbbox()


def flags(old, new, d, threshold, box=None):
    out = []
    if old.get("frozen") and new.get("frozen"):
        if box:
            out.append(f"image changed in {box[2] - box[0]}x{box[3] - box[1]} at {box[0]},{box[1]}")
    elif d is not None and d > threshold:
        out.append(f"image changed ({d:.0f})")
    if old["survived"] and not new["survived"]:
        out.append(f"crashed (exit {new['exit']})")
    gained = sorted(set(new["issues"]) - set(old["issues"]))
    if gained:
        out.append("new log issues: " + ", ".join(gained))
    # Settled memory when both runs have it: the load peak swings by 50 MB between runs of one build.
    key = "tree_private_dirty_mb" if "tree_private_dirty_mb" in old and "tree_private_dirty_mb" in new else "peak_tree_private_dirty_mb"
    a, b = old[key], new[key]
    if b > a * 1.2 + 20:
        out.append(f"memory {a:.0f} -> {b:.0f} MB")
    return out


def fit(img):
    img = img.convert("RGB")
    img.thumbnail(CELL)
    return img


def crop_pair(a, b, box, preview=None):
    """Preview | old | new, cropped to `box` plus a margin, each at most CELL."""
    pad = 32
    imgs = [Image.open(a), Image.open(b)]
    w, h = imgs[1].size
    box = (max(box[0] - pad, 0), max(box[1] - pad, 0), min(box[2] + pad, w), min(box[3] + pad, h))
    cells = [fit(i.crop(box)) for i in imgs]
    try:
        cells.insert(0, fit(Image.open(preview)))
    except (OSError, ValueError, TypeError, AttributeError):
        pass
    out = Image.new("RGB", (sum(c.width for c in cells) + 4 * (len(cells) - 1), max(c.height for c in cells)), "red")
    x = 0
    for c in cells:
        out.paste(c, (x, 0))
        x += c.width + 4
    return out


def approve(ref, new, ids):
    """Make NEW's shots and results of `ids` the approved reference in REF."""
    ref.mkdir(parents=True, exist_ok=True)
    fresh = {r["id"]: r for r in json.loads((new / "results.json").read_text()) if r["id"] in ids}
    path = ref / "results.json"
    kept = json.loads(path.read_text()) if path.exists() else []
    rows = {r["id"]: r for r in kept} | fresh
    path.write_text(json.dumps(list(rows.values()), indent=1))
    for wid in fresh:
        if (new / f"{wid}.png").exists():
            shutil.copyfile(new / f"{wid}.png", ref / f"{wid}.png")
    missing = sorted(set(ids) - fresh.keys())
    if missing:
        sys.exit(f"not in {new}: {', '.join(missing)}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("old")
    ap.add_argument("new")
    ap.add_argument("--out", default="crops")
    ap.add_argument("--threshold", type=float, default=6)
    ap.add_argument("--approve", nargs="+", metavar="ID")
    args = ap.parse_args()
    old_dir, new_dir = Path(args.old), Path(args.new)
    if args.approve:
        approve(old_dir, new_dir, args.approve)
        print(f"approved {len(args.approve)} into {old_dir}")
        return
    old = {r["id"]: r for r in json.loads((old_dir / "results.json").read_text())}
    new = {r["id"]: r for r in json.loads((new_dir / "results.json").read_text())}
    out = Path(args.out)
    ids = sorted(old.keys() & new.keys())
    flagged = 0
    for wid in ids:
        a, b = old_dir / f"{wid}.png", new_dir / f"{wid}.png"
        shots = a.exists() and b.exists()
        d = diff(a, b) if shots else None
        box = changed_box(a, b) if shots else None
        f = flags(old[wid], new[wid], d, args.threshold, box)
        if not f:
            continue
        flagged += 1
        print(f"!! {wid} {new[wid]['title'][:40]}: " + "; ".join(f))
        if shots and box:
            try:
                meta = json.loads((WORKSHOP / wid / "project.json").read_text(encoding="utf-8-sig"))
            except (OSError, ValueError):
                meta = {}
            out.mkdir(parents=True, exist_ok=True)
            crop_pair(a, b, box, WORKSHOP / wid / meta.get("preview", "-")).save(out / f"{wid}.png")
    live = sum(not (old[w].get("frozen") and new[w].get("frozen")) for w in ids)
    only = sorted(old.keys() ^ new.keys())
    print(f"{flagged} of {len(ids)} flagged ({live} live, compared loosely)"
          + (f"; crops in {out}/" if flagged else "") + (f"; only on one side: {', '.join(only)}" if only else ""))
    sys.exit(1 if flagged else 0)


if __name__ == "__main__":
    main()
