#!/usr/bin/env bash
# Frame-path regression: the UI thread must not make synchronous X round trips
# while the window is idle or receiving output.
#
# Why this exists: the freeze this project was chasing stayed invisible because
# each fix was checked against its own patch rather than against the traffic
# actually written to the X socket. The field stack was
# `libxcb poll <- x11rb GetPropertyReply <- winit PropIterator::next_window`:
# three `_NET_WM_STATE` reads and four `GetGeometry` reads per frame looked
# harmless in the source and were ~400 round trips a second at 60 fps, each one
# able to park the process forever.
#
# `ci/xcount.c` is an LD_PRELOAD shim that parses the request bytes this
# process writes to its X socket and counts them per opcode on the main thread.
# The numbers it prints are the ones the servers actually received.
#
# Usage: ci/x11-roundtrips.sh [binary]     (default: target/release/myterm)
#
# Requirements: Xvfb, cc. Exits 0 when the counts are zero, 77 (skipped) when
# Xvfb is missing, 1 otherwise.

set -euo pipefail

BIN="${1:-target/release/myterm}"
if [ ! -x "$BIN" ]; then
  echo "no binary at $BIN (build one with: cargo build --release)" >&2
  exit 1
fi
if ! command -v Xvfb >/dev/null 2>&1; then
  echo "Xvfb not installed; skipping the round-trip check" >&2
  exit 77
fi
# `xdpyinfo` lives in x11-utils, which is not pulled in by `xvfb`. A missing
# probe tool read as "the display never came up", which sent three CI runs
# chasing a server problem that did not exist.
if ! command -v xdpyinfo >/dev/null 2>&1; then
  echo "xdpyinfo not installed (package x11-utils); skipping the round-trip check" >&2
  exit 77
fi
if ! command -v cc >/dev/null 2>&1; then
  echo "cc not installed; skipping the round-trip check" >&2
  exit 77
fi
# Checked up front rather than after the first forty seconds. The repaint
# phase is not optional: see the note where it runs.
if ! command -v xdotool >/dev/null 2>&1; then
  echo "xdotool not installed; cannot drive the repaint phase" >&2
  exit 77
fi
if ! command -v xwininfo >/dev/null 2>&1; then
  echo "xwininfo not installed (package x11-utils); cannot verify the window" >&2
  exit 77
fi

HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$(mktemp -d)"
# Pick a display nothing is using. A runner can have leftovers in /tmp, and a
# fixed number then fails with "server is already active" long before the
# application is involved.
pick_display() {
  for candidate in ${XVFB_DISPLAY_NUM:-} 98 99 97 96 95 94 93 92 91 90; do
    [ -n "$candidate" ] || continue
    case "$candidate" in :*) num="$candidate" ;; *) num=":$candidate" ;; esac
    if [ ! -e "/tmp/.X${num#:}-lock" ] && ! xdpyinfo -display "$num" >/dev/null 2>&1; then
      echo "$num"
      return 0
    fi
  done
  return 1
}
DISPLAY_NUM="$(pick_display)" || {
  echo "no free X display for the round-trip check" >&2
  exit 1
}
XVFB_PID=""
APP_PID=""

cleanup() {
  [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null || true
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null || true
  if [ -z "${KEEP_WORK:-}" ]; then rm -rf "$WORK"; else echo "kept: $WORK"; fi
}
trap cleanup EXIT

cc -O1 -shared -fPIC -o "$WORK/xcount.so" "$HERE/xcount.c" -ldl -lpthread

# A private, isolated display: never the user's desktop.
Xvfb "$DISPLAY_NUM" -screen 0 1280x800x24 -nolisten tcp >"$WORK/xvfb.log" 2>&1 &
XVFB_PID=$!
# 0.25 s x 240 = a minute. A cold GitHub runner took longer than the ten
# seconds this used to allow, and the check read that as "Xvfb is broken".
for _ in $(seq 1 240); do
  if xdpyinfo -display "$DISPLAY_NUM" >/dev/null 2>&1; then break; fi
  if ! kill -0 "$XVFB_PID" 2>/dev/null; then break; fi
  sleep 0.25
done
if ! xdpyinfo -display "$DISPLAY_NUM" >/dev/null 2>&1; then
  echo "Xvfb did not come up on $DISPLAY_NUM" >&2
  echo "--- xvfb.log ($(wc -c <"$WORK/xvfb.log" 2>/dev/null || echo 0) bytes) ---" >&2
  cat "$WORK/xvfb.log" >&2 || true
  echo "--- /tmp/.X*-lock ---" >&2
  ls -l /tmp/.X*-lock 2>/dev/null >&2 || true
  echo "--- xvfb process ---" >&2
  ps -o pid,stat,args -p "$XVFB_PID" 2>/dev/null >&2 || echo "gone" >&2
  echo "--- binaries ---" >&2
  command -v Xvfb xdpyinfo xvfb-run >&2 2>&1 || true
  echo "--- direct start attempt on :77 ---" >&2
  timeout 10 Xvfb :77 -screen 0 640x480x24 -nolisten tcp >&2 2>&1 &
  sleep 2
  xdpyinfo -display :77 >/dev/null 2>&1 && echo ":77 works" >&2 || echo ":77 also fails" >&2
  pkill -f "Xvfb :77" 2>/dev/null || true
  exit 1
fi

mkdir -p "$WORK/home"
# `--recover` is not passed: this is a cold start with no layout, so nothing
# has to reconnect and the run is only measuring the frame path.
XCOUNT_OUT="$WORK/counts.txt" XCOUNT_STACKS="$WORK/stacks.txt" \
LD_PRELOAD="$WORK/xcount.so" MYTERM_HOME="$WORK/home" MYTERM_DISABLE_DAEMON=1 DISPLAY="$DISPLAY_NUM" \
  "$BIN" >"$WORK/app.log" 2>&1 &
APP_PID=$!

# Startup: the window appears, the first frame reads state once. Those reads are
# expected - this check is about the steady state.
sleep 20
if ! kill -0 "$APP_PID" 2>/dev/null; then
  echo "the application exited during startup" >&2
  tail -40 "$WORK/app.log" >&2 || true
  exit 1
fi

echo "== idle window (20 s) =="
sleep 20
IDLE_MARK=$(wc -l <"$WORK/counts.txt")

# The second phase is a *drawing* window, not just a blinking cursor. The field
# freeze grew out of the repaint loop, so measuring only an idle window would
# miss a round trip that runs once per painted frame. Mouse motion is what the
# original investigation used to prove events still reached a frozen client;
# here it keeps egui repainting, which is the load the check cares about.
echo "== window under continuous repaint (20 s) =="
if command -v xdotool >/dev/null 2>&1; then
  # `xdotool search --name` relies on `_NET_WM_NAME`, which a bare Xvfb has no
  # window manager to expose. `xwininfo -tree` reads the plain `WM_NAME` that
  # winit always sets, so that is what ids the window here. `|| true`: a miss
  # makes the helper exit non-zero, and under `pipefail` that used to abort the
  # check before it printed a verdict.
  WINDOW_ID="$(xwininfo -display "$DISPLAY_NUM" -root -tree 2>/dev/null \
    | grep -i 'myterm' | head -1 \
    | sed -n 's/^\( *\)\(0x[0-9a-fA-F]*\).*/\2/p' || true)"
  if [ -n "$WINDOW_ID" ]; then
    (
      end=$((SECONDS + 20))
      while [ "$SECONDS" -lt "$end" ]; do
        # `DISPLAY=...` in the environment rather than `--display`: the latter
        # is only accepted before the subcommand in older xdotool releases and
        # prints "unknown opt" noise on every call when placed after it. The
        # point is only to make the window repaint, which any pointer motion
        # over it does.
        DISPLAY="$DISPLAY_NUM" xdotool mousemove \
          $((RANDOM % 600 + 100)) $((RANDOM % 400 + 100)) >/dev/null 2>&1 || true
        sleep 0.05
      done
    ) &
    REPAINT_PID=$!
    wait "$REPAINT_PID" 2>/dev/null || true
  else
    echo "FAIL: no myterm window appeared; the startup check would be vacuous" >&2
    exit 1
  fi
else
  # Not a degraded pass: the per-frame regression this check exists for only
  # shows up while the window repaints, so a run without input injection would
  # report success for the bug it was built to catch. The tool is checked
  # before the run starts; this is the belt-and-braces branch.
  echo "xdotool disappeared mid-run; cannot drive the repaint phase" >&2
  exit 77
fi
REPAINT_MARK=$(wc -l <"$WORK/counts.txt")
echo "counts before repaint: $IDLE_MARK lines; after: $REPAINT_MARK lines"

python3 - "$WORK/counts.txt" <<'PY'
import re
import sys
path = sys.argv[1]
lines = open(path).read().splitlines()
# Every five seconds the shim prints a block: a header then one line per op.
blocks, current = [], None
for line in lines:
    if line.startswith("---"):
        match = re.search(r"t=([0-9.]+)s", line)
        current = {
            "header": line,
            "ops": {},
            "driver": {},
            "t": float(match.group(1)) if match else 0.0,
        }
        blocks.append(current)
    elif current is not None and "  " in line:
        parts = line.strip().split()
        # "op 14 3", "op 14 3 (driver 290)" or "GetProperty atom 252 3"
        if parts and parts[0] == "op":
            op = int(parts[1])
            current["ops"][op] = int(parts[2])
            if len(parts) >= 5 and parts[3] == "(driver":
                count = parts[4].strip(")")
                if count.isdigit():
                    current["driver"][op] = int(count)
        elif parts and parts[0] == "GetProperty":
            current["ops"][("atom", int(parts[2]))] = int(parts[3])
# Ignore everything before t=25s. A cold runner can take 8-12s to draw the
# first frame; blocks[2:] began at 10s and counted the first frame's legitimate
# geometry reads as a regression. Each block is complete because the shim
# prints on a five-second timer.
steady = [block for block in blocks if block.get("t", 0.0) >= 25.0]
if not steady:
    steady = blocks[2:]
if not steady:
    print("FAIL: no steady-state samples were recorded", file=sys.stderr)
    sys.exit(1)
bad, driver = {}, {}
for block in steady:
    for op, count in block["ops"].items():
        if op not in (14, 20, 40) or not count:
            continue
        own = count - block["driver"].get(op, 0)
        if own > 0:
            bad[op] = bad.get(op, 0) + own
        if block["driver"].get(op):
            driver[op] = driver.get(op, 0) + block["driver"][op]
if driver:
    print("note: driver-issued round trips (Mesa/llvmpipe, not our code): "
          + ", ".join(f"op {op}: {n}" for op, n in sorted(driver.items())))
if bad:
    names = {14: "GetGeometry", 20: "GetProperty", 40: "TranslateCoordinates"}
    print("FAIL: steady-state synchronous round trips on the main thread:", file=sys.stderr)
    for op, count in sorted(bad.items()):
        label = names.get(op, f"op {op}")
        print(f"  {label}: {count}", file=sys.stderr)
    print(f"\nFull counts: {path}", file=sys.stderr)
    sys.exit(1)
print(f"OK: {len(steady)} steady-state samples with no application-issued "
      f"GetGeometry/GetProperty/TranslateCoordinates")
PY
