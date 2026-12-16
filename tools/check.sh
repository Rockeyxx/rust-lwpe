#!/bin/bash
# One headless check: private sway, tools/baseline.py on each build, tools/compare.py, one summary line.
# usage: tools/check.sh <out-dir> <ref-dir|old-binary> <new-binary> [ids...]
#   ref-dir: approved shots (tools/compare.py --approve) or an earlier run; a binary is run first instead.
#   Env: WLR_RENDER_DRM_DEVICE picks sway's GPU, RUST_LWPE_GPU the daemon's; NAME the runtime dir (default lwpe-check).
# Exits like compare.py: 0 clean, 1 flagged; crops of flagged items in <out-dir>/crops.
set -u
OUT=$(realpath -m "$1"); REF=$2; NEW=$(realpath "$3"); shift 3
TOOLS=$(dirname "$(realpath "$0")")
RT=/run/user/$(id -u)/${NAME:-lwpe-check}
mkdir -p "$RT" "$OUT"/{cfg,state,cache} && chmod 700 "$RT"
export XDG_RUNTIME_DIR=$RT XDG_CONFIG_HOME=$OUT/cfg XDG_STATE_HOME=$OUT/state XDG_CACHE_HOME=$OUT/cache
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WAYLAND_DISPLAY=wayland-1 SWAYSOCK=$RT/ipc.sock
unset DISPLAY HYPRLAND_INSTANCE_SIGNATURE
printf 'output HEADLESS-1 resolution 1920x1080\n' > "$OUT/sway.conf"
setsid sway -c "$OUT/sway.conf" >"$OUT/sway.log" 2>&1 </dev/null & SW=$!
trap 'kill $SW 2>/dev/null' EXIT
for _ in $(seq 50); do [ -e "$RT/wayland-1" ] && break; sleep 0.1; done
[ -e "$RT/wayland-1" ] || { echo "sway did not start, see $OUT/sway.log"; exit 2; }
run() { python3 "$TOOLS/baseline.py" --out "$2" --output HEADLESS-1 --engine "$1 run {id} --output {output}" "${@:3}" >"$2.log"; }
if [ -x "$REF" ] && [ ! -d "$REF" ]; then run "$(realpath "$REF")" "$OUT/old" "$@"; REF=$OUT/old; fi
run "$NEW" "$OUT/new" "$@"
python3 "$TOOLS/compare.py" "$REF" "$OUT/new" --out "$OUT/crops"
