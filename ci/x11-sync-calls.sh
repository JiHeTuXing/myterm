#!/usr/bin/env bash
# Guard against new synchronous XIM/Xlib waits in the vendored X11 backend.
#
# The 12-04 field freeze was not one bad call; it was a family of calls that
# wait for another process with no deadline (`XOpenIM`, `XSetICValues`,
# `XCreateIC`, `x11rb`'s `.reply()`). The recovery layer can only rescue a
# process after the window exists, so a new call on the startup path must not
# slip in silently.
#
# The baseline records the code text (not line numbers) of every matching call.
# Moving a call within a file is fine; adding, removing or changing one fails
# until the baseline is reviewed. When a new call is intentional, add it to the
# baseline in the same commit and explain in the message which timeout or
# supervisor covers it.
#
# Usage: ci/x11-sync-calls.sh

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BASELINE="$ROOT/ci/x11-sync-calls.baseline"
DIR="$ROOT/vendor/winit/src/platform_impl/linux/x11"
PATTERN='XOpenIM|XCloseIM|XGetIMValues|XSetICValues|XCreateIC|XDestroyIC|XFilterEvent|XGetICValues|XSetICFocus|XUnsetICFocus|XIfEvent|XSync\b|XGetModifierMapping|XQueryKeymap|XkbGetState|\.reply\(\)|get_property\(|get_geometry\(|translate_coords?\(|get_input_focus\('

if [ ! -d "$DIR" ]; then
  echo "no vendored X11 backend at $DIR" >&2
  exit 1
fi

actual="$(mktemp)"
PATTERN+='|\.check\(\)|XkbSetDetectableAutoRepeat'
trap 'rm -f "$actual"' EXIT

python3 - "$DIR" "$PATTERN" >"$actual" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
pattern = re.compile(sys.argv[2])
forbidden = re.compile(r'\b(?:XIfEvent|XSync|XGetModifierMapping)\b|\.\s*(?:reply|check)\s*\(\s*\)')
rows = []
for path in sorted(root.rglob("*.rs")):
    rel = path.relative_to(root).as_posix()
    text = path.read_text(errors="replace")
    code = re.sub(r'/\*.*?\*/|//[^\n]*', ' ', text, flags=re.S)
    if match := forbidden.search(code):
        sys.exit(f"{rel}: unbounded X11 wait is not allowed: {match.group()}")
    for line in text.splitlines():
        stripped = line.lstrip()
        if stripped.startswith("//") or "UnexpectedNull" in line:
            continue
        if pattern.search(line):
            rows.append(f"{rel}\t{stripped}")
print("\n".join(sorted(rows)))
PY

if ! diff -u "$BASELINE" "$actual"; then
  echo >&2
  echo "A synchronous XIM/Xlib wait changed in the vendored X11 backend." >&2
  echo "Either give it a deadline/supervisor and update ci/x11-sync-calls.baseline," >&2
  echo "or do not add it. The second field freeze came from exactly this family." >&2
  exit 1
fi

echo "OK: no new synchronous XIM/Xlib waits in the vendored X11 backend"
