#!/usr/bin/env python3
"""Resolve a memtrack.so report into live bytes per call stack, symbolised with
each library's dynamic symbols (works on stripped binaries that export symbols).

usage: resolve.py report.txt [--focus SUBSTR] [--top N]
--focus groups stacks by their first frame whose library path contains SUBSTR.
"""
import bisect, collections, re, subprocess, sys

args = sys.argv[1:]
report = args[0]
focus = args[args.index("--focus") + 1] if "--focus" in args else None
top = int(args[args.index("--top") + 1]) if "--top" in args else 40

sites, maps = [], []
for line in open(report):
    if line.startswith("SITE "):
        p = line.split()
        sites.append((int(p[1]), int(p[2]), [int(x, 16) for x in p[3:]]))
    elif line.startswith("MAP "):
        p = line[4:].split()
        if len(p) >= 6 and "x" in p[1]:
            lo, hi = (int(x, 16) for x in p[0].split("-"))
            maps.append((lo, hi, int(p[2], 16), p[5]))
maps.sort()

_syms, _loads = {}, {}


def syms(path):
    if path not in _syms:
        out = subprocess.run(["nm", "-D", "--defined-only", "-C", path], capture_output=True, text=True).stdout
        out += subprocess.run(["nm", "-C", path], capture_output=True, text=True).stdout
        s = sorted({(int(a, 16), n) for a, t, n in re.findall(r"^([0-9a-f]+) ([TtWw]) (.+)$", out, re.M)})
        _syms[path] = ([a for a, _ in s], [n for _, n in s])
        loads = []
        for m in re.finditer(r"LOAD\s+0x([0-9a-f]+)\s+0x([0-9a-f]+)", subprocess.run(["readelf", "-lW", path], capture_output=True, text=True).stdout):
            loads.append((int(m.group(1), 16), int(m.group(2), 16)))
        _loads[path] = loads
    return _syms[path], _loads[path]


def name(pc):
    i = bisect.bisect_right(maps, (pc, 1 << 64)) - 1
    if i < 0 or not (maps[i][0] <= pc < maps[i][1]):
        return "?", f"{pc:#x}"
    lo, hi, off, path = maps[i]
    fileoff = pc - lo + off
    (addrs, names), loads = syms(path)
    vaddr = fileoff
    for o, v in loads:
        if o <= fileoff:
            vaddr = fileoff - o + v
    j = bisect.bisect_right(addrs, vaddr) - 1
    lib = path.rsplit("/", 1)[-1]
    return path, f"{lib}:{names[j] if j >= 0 else hex(vaddr)}"


total = sum(s[0] for s in sites)
print(f"live tracked heap in sites >=64KiB: {total/2**20:.1f} MiB over {len(sites)} stacks\n")
if focus:
    agg = collections.Counter()
    for live, cnt, pcs in sites:
        key = "(no frame in focus lib)"
        for pc in pcs:
            path, n = name(pc)
            if focus in path:
                key = n
                break
        agg[key] += live
    for k, v in agg.most_common(top):
        print(f"{v/2**20:9.1f} MiB  {k[:180]}")
else:
    for live, cnt, pcs in sorted(sites, reverse=True)[:top]:
        print(f"{live/2**20:9.1f} MiB in {cnt} blocks")
        for pc in pcs:
            print("     ", name(pc)[1][:160])
