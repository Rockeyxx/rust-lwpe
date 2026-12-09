#!/usr/bin/env python3
"""Self-check for compare.py: python3 tools/test_compare.py"""
import tempfile
from pathlib import Path

from PIL import Image

from compare import diff, flags

run = {"survived": True, "exit": None, "issues": [], "peak_tree_private_dirty_mb": 100.0}
assert flags(run, run, 3.0, 12) == []
assert flags(run, run, 40.0, 12) == ["image changed (40)"]
assert flags(run, {**run, "survived": False, "exit": 101}, None, 12) == ["crashed (exit 101)"]
assert flags(run, {**run, "issues": ["exception"]}, None, 12) == ["new log issues: exception"]
assert flags(run, {**run, "peak_tree_private_dirty_mb": 115.0}, None, 12) == []
assert flags(run, {**run, "peak_tree_private_dirty_mb": 200.0}, None, 12) == ["memory 100 -> 200 MB"]

with tempfile.TemporaryDirectory() as d:
    black, white = Path(d, "b.png"), Path(d, "w.png")
    Image.new("RGB", (1920, 1080), "black").save(black)
    Image.new("RGB", (1920, 1080), "white").save(white)
    assert diff(black, black) == 0
    assert diff(black, white) == 255
print("ok")
