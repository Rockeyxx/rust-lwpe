#!/usr/bin/env python3
"""Compare two tools/baseline.py runs, for example a main build and a branch build.

Lists items whose screenshot changed a lot, that stopped running, gained log
issues or grew in memory, and writes a sheet with preview | old | new per item.
Animated wallpapers differ a little between runs; look at the sheet for those.

Usage:
  tools/compare.py OLD_DIR NEW_DIR [--sheet sheet.png] [--threshold 6]
Exits 1 when something is flagged.
"""
import argparse, json, sys
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageStat

from baseline import WORKSHOP

CELL = (320, 180)


def diff(a, b):
    small = lambda p: Image.open(p).convert("RGB").resize((64, 36))
    return sum(ImageStat.Stat(ImageChops.difference(small(a), small(b))).mean) / 3


def flags(old, new, d, threshold):
    out = []
    if d is not None and d > threshold:
        out.append(f"image changed ({d:.0f})")
    if old["survived"] and not new["survived"]:
        out.append(f"crashed (exit {new['exit']})")
    gained = sorted(set(new["issues"]) - set(old["issues"]))
    if gained:
        out.append("new log issues: " + ", ".join(gained))
    a, b = old["peak_tree_private_dirty_mb"], new["peak_tree_private_dirty_mb"]
    if b > a * 1.2 + 20:
        out.append(f"memory {a:.0f} -> {b:.0f} MB")
    return out


def cell(path):
    img = Image.new("RGB", CELL, "gray")
    try:
        img.paste(Image.open(path).convert("RGB").resize(CELL))
    except (OSError, ValueError):
        pass
    return img


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("old")
    ap.add_argument("new")
    ap.add_argument("--sheet", default="sheet.png")
    ap.add_argument("--threshold", type=float, default=6)
    args = ap.parse_args()
    old_dir, new_dir = Path(args.old), Path(args.new)
    old = {r["id"]: r for r in json.loads((old_dir / "results.json").read_text())}
    new = {r["id"]: r for r in json.loads((new_dir / "results.json").read_text())}
    rows, flagged = [], 0
    for wid in sorted(old.keys() & new.keys()):
        a, b = old_dir / f"{wid}.png", new_dir / f"{wid}.png"
        d = diff(a, b) if a.exists() and b.exists() else None
        f = flags(old[wid], new[wid], d, args.threshold)
        flagged += bool(f)
        print(f"{'!!' if f else 'ok'} {wid} {new[wid]['title'][:40]}" + (": " + "; ".join(f) if f else ""))
        try:
            meta = json.loads((WORKSHOP / wid / "project.json").read_text(encoding="utf-8-sig"))
        except (OSError, ValueError):
            meta = {}
        rows.append((f"{wid} {new[wid]['title'][:40]}  " + "; ".join(f), f, [WORKSHOP / wid / meta.get("preview", "-"), a, b]))
    sheet = Image.new("RGB", (CELL[0] * 3, (CELL[1] + 20) * len(rows)), "black")
    draw = ImageDraw.Draw(sheet)
    for i, (label, f, paths) in enumerate(rows):
        y = i * (CELL[1] + 20)
        draw.text((4, y + 4), label, fill="red" if f else "white")
        for j, p in enumerate(paths):
            sheet.paste(cell(p), (j * CELL[0], y + 20))
    sheet.save(args.sheet)
    print(f"{flagged} of {len(rows)} flagged; sheet: {args.sheet}")
    sys.exit(1 if flagged else 0)


if __name__ == "__main__":
    main()
