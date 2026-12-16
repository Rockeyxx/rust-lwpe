#!/usr/bin/env python3
"""Self-check for compare.py: python3 tools/test_compare.py"""
import tempfile
from pathlib import Path

from PIL import Image

from compare import approve, changed_box, crop_pair, diff, flags

run = {"survived": True, "exit": None, "issues": [], "peak_tree_private_dirty_mb": 100.0}
assert flags(run, run, 3.0, 12) == []
assert flags(run, run, 40.0, 12) == ["image changed (40)"]
assert flags(run, {**run, "survived": False, "exit": 101}, None, 12) == ["crashed (exit 101)"]
assert flags(run, {**run, "issues": ["exception"]}, None, 12) == ["new log issues: exception"]
assert flags(run, {**run, "peak_tree_private_dirty_mb": 115.0}, None, 12) == []
assert flags(run, {**run, "peak_tree_private_dirty_mb": 200.0}, None, 12) == ["memory 100 -> 200 MB"]
settled = {**run, "tree_private_dirty_mb": 50.0}
assert flags(settled, {**settled, "peak_tree_private_dirty_mb": 200.0}, None, 12) == []
assert flags(settled, {**settled, "tree_private_dirty_mb": 120.0}, None, 12) == ["memory 50 -> 120 MB"]
# Frozen on both sides: any changed pixel counts, however small the mean difference.
still = {**run, "frozen": True}
assert flags(still, still, 0.1, 12, (10, 20, 30, 40)) == ["image changed in 20x20 at 10,20"]
assert flags(still, still, 0.0, 12, None) == []
assert flags(run, still, 3.0, 12, (0, 0, 5, 5)) == []

with tempfile.TemporaryDirectory() as d:
    black, white = Path(d, "b.png"), Path(d, "w.png")
    Image.new("RGB", (1920, 1080), "black").save(black)
    Image.new("RGB", (1920, 1080), "white").save(white)
    assert diff(black, black) == 0
    assert diff(black, white) == 255
    assert changed_box(black, black) is None
    dot = Path(d, "dot.png")
    img = Image.new("RGB", (1920, 1080), "black")
    img.putpixel((100, 50), (255, 0, 0))
    img.save(dot)
    assert changed_box(black, dot) == (100, 50, 101, 51)
    pair = crop_pair(black, dot, (100, 50, 101, 51))
    assert pair.width <= 1000 and pair.height <= 400
    ref, new = Path(d, "ref"), Path(d, "new")
    ref.mkdir(); new.mkdir()
    (new / "results.json").write_text('[{"id": "1"}, {"id": "2"}]')
    (new / "1.png").write_bytes(b"png1")
    (ref / "results.json").write_text('[{"id": "1", "old": true}, {"id": "3"}]')
    approve(ref, new, ["1"])
    import json
    assert json.loads((ref / "results.json").read_text()) == [{"id": "1"}, {"id": "3"}]
    assert (ref / "1.png").read_bytes() == b"png1"
print("ok")
