#!/usr/bin/env bash
set -euo pipefail

binary=$(realpath "${1:?usage: bash scripts/gui-smoke.sh path/to/impartus-gui}")
root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

timeout 15s gst-launch-1.0 -q filesrc location="$root/gui/impartus-gui/fixtures/minimal_h264.ts" \
  ! tsdemux ! h264parse ! decodebin ! fakesink

cd "$scratch"
unset WAYLAND_DISPLAY IMPARTUS_USERNAME IMPARTUS_PASSWORD
export HOME="$scratch" XDG_CONFIG_HOME="$scratch/config" XDG_STATE_HOME="$scratch/state" XDG_RUNTIME_DIR="$scratch"
xvfb-run -a -s '-screen 0 1440x900x24' bash -eu -s -- "$binary" <<'SMOKE'
  "$1" --demo &
  pid=$!
  trap "kill $pid 2>/dev/null || true" EXIT
  window=$(timeout 30s xdotool search --sync --onlyvisible --limit 1 --name "^Impartus$")
  xdotool windowfocus "$window" key 2 3 1
  xdotool getwindowgeometry "$window"
  kill -0 "$pid"
SMOKE
