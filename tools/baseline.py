#!/usr/bin/env python3
"""Compatibility/memory baseline harness (work plan step 0).

Runs each Workshop item for a fixed time on a Wayland output (meant for a
headless nested compositor, never the user's desktop output) and records exit
code, stderr summary, peak RSS, Private_Dirty, DRM device + GPU engine time
(from /proc/<pid>/fdinfo) and a screenshot.

Usage:
  WAYLAND_DISPLAY=wayland-2 tools/baseline.py --out DIR --output HEADLESS-1 \
      [--engine CMD] [--seconds 20] [IDS...]

--engine is a command template; {id} and {output} are substituted. Default is
the reference linux-wallpaperengine.

rust-lwpe runs on its test clock (RUST_LWPE_TEST_TIME, --test-time seconds) and
holds that frame. A second shot one second later sets "frozen" when nothing moved;
video, web and clock wallpapers stay live.
"""
import argparse, json, os, re, shlex, subprocess, sys, time
from pathlib import Path

WORKSHOP = Path.home() / ".var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/workshop/content/431960"
REF = ("/usr/bin/linux-wallpaperengine --screen-root {output} --bg {id} --silent --fps 16 "
       "--disable-mouse --disable-parallax")


def kb(text, key):
    m = re.search(rf"^{key}:\s+(\d+) kB", text, re.M)
    return int(m.group(1)) if m else 0


def drm_usage(pid):
    """Return {render_node: gfx_ns} summed over the process' DRM fds."""
    out = {}
    fd_dir = Path(f"/proc/{pid}/fd")
    try:
        fds = list(fd_dir.iterdir())
    except OSError:
        return out
    seen = set()
    for fd in fds:
        try:
            target = os.readlink(fd)
            if not target.startswith("/dev/dri/"):
                continue
            info = (Path(f"/proc/{pid}/fdinfo") / fd.name).read_text()
        except OSError:
            continue
        cid = re.search(r"drm-client-id:\s+(\d+)", info)
        if cid and cid.group(1) in seen:
            continue  # same client shared by several fds
        if cid:
            seen.add(cid.group(1))
        ns = sum(int(v) for v in re.findall(r"drm-engine-[\w-]+:\s+(\d+) ns", info))
        out[target] = out.get(target, 0) + ns
    return out


def proc_tree(pid):
    """pid plus all descendants (CEF/mpv helpers count toward the total)."""
    pids, todo = [pid], [pid]
    while todo:
        p = todo.pop()
        try:
            kids = Path(f"/proc/{p}/task/{p}/children").read_text().split()
        except OSError:
            kids = []
        for k in kids:
            pids.append(int(k)); todo.append(int(k))
    return pids


def run_one(wid, args, outdir):
    proj = WORKSHOP / wid / "project.json"
    try:
        meta = json.loads(proj.read_text(encoding="utf-8-sig"))
    except Exception:
        meta = {}
    cmd = shlex.split(args.engine.format(id=wid, output=args.output))
    errpath = outdir / f"{wid}.log"
    t0 = time.time()
    with open(errpath, "wb") as log:
        env = {**os.environ, "RUST_LWPE_TEST_TIME": str(args.test_time)}
        p = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT, start_new_session=True, env=env)
        peak_rss = peak_pd = peak_tree_pd = last_tree_pd = 0
        gpu0, gpu_last, shots = None, {}, 0
        shot, again = outdir / f"{wid}.png", outdir / f"{wid}.again.png"
        while p.poll() is None and time.time() - t0 < args.seconds:
            time.sleep(0.5)
            try:
                st = Path(f"/proc/{p.pid}/status").read_text()
                peak_rss = max(peak_rss, kb(st, "VmHWM"))
                peak_pd = max(peak_pd, kb(Path(f"/proc/{p.pid}/smaps_rollup").read_text(), "Private_Dirty"))
                tree = 0
                for c in proc_tree(p.pid):
                    try:
                        tree += kb(Path(f"/proc/{c}/smaps_rollup").read_text(), "Private_Dirty")
                    except OSError:
                        pass
                peak_tree_pd, last_tree_pd = max(peak_tree_pd, tree), tree
                u = drm_usage(p.pid)
                if u:
                    if gpu0 is None:
                        gpu0 = (time.time(), u)
                    gpu_last = (time.time(), u)
            except OSError:
                pass
            if shots < 2 and time.time() - t0 >= args.shot_at + shots:
                subprocess.run(["grim", "-o", args.output, str(again if shots else shot)])
                shots += 1
        alive = p.poll() is None
        if alive:
            os.killpg(p.pid, 15)
            try:
                p.wait(5)
            except subprocess.TimeoutExpired:
                os.killpg(p.pid, 9); p.wait()
    frozen = shot.exists() and again.exists() and shot.read_bytes() == again.read_bytes()
    again.unlink(missing_ok=True)
    text = errpath.read_text(errors="replace")
    gpu = {}
    if gpu0 and gpu_last and gpu_last[0] > gpu0[0]:
        dt = gpu_last[0] - gpu0[0]
        for dev, ns in gpu_last[1].items():
            gpu[dev] = round(100 * (ns - gpu0[1].get(dev, 0)) / 1e9 / dt, 1)
    issues = {
        "text-unsupported": "Text objects are not supported",
        "script-error": r"(?i)script.*(error|fail)",
        "puppet-unsupported": r"(?i)(MDLV|puppet)",
        "json-type-error": r"type_error|\[json\.exception",
        "egl-fail": r"(?i)egl.*fail",
        "exception": r"(?i)terminate called|uncaught exception|what\(\)",
    }
    return {
        "id": wid,
        "type": meta.get("type", "?").lower(),
        "title": meta.get("title", "?"),
        "survived": alive,
        "frozen": frozen,
        "exit": None if alive else p.returncode,
        "seconds": round(time.time() - t0, 1),
        "peak_rss_mb": round(peak_rss / 1024, 1),
        "peak_private_dirty_mb": round(peak_pd / 1024, 1),
        "peak_tree_private_dirty_mb": round(peak_tree_pd / 1024, 1),
        "tree_private_dirty_mb": round(last_tree_pd / 1024, 1),
        "gpu_busy_pct": gpu,
        "issues": [k for k, rx in issues.items() if re.search(rx, text)],
        "log_lines": text.count("\n"),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--output", default="HEADLESS-1")
    ap.add_argument("--engine", default=REF)
    ap.add_argument("--seconds", type=float, default=20)
    ap.add_argument("--shot-at", type=float, default=15)
    ap.add_argument("--test-time", type=float, default=5)
    ap.add_argument("ids", nargs="*")
    args = ap.parse_args()
    if "HEADLESS" not in args.output and os.environ.get("BASELINE_ALLOW_REAL_OUTPUT") != "1":
        sys.exit("refusing to draw on a real output; use a headless compositor")
    outdir = Path(args.out); outdir.mkdir(parents=True, exist_ok=True)
    ids = args.ids or sorted(p.name for p in WORKSHOP.iterdir() if p.is_dir())
    results = []
    for wid in ids:
        r = run_one(wid, args, outdir)
        print(json.dumps(r), flush=True)
        results.append(r)
        time.sleep(1)
    (outdir / "results.json").write_text(json.dumps(results, indent=1))


if __name__ == "__main__":
    main()
