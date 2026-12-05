#!/usr/bin/env bash
# Guard against new synchronous XIM/Xlib waits in the vendored X11 backend.
#
# The 12-04 field freeze was not one bad call; it was a family of calls that
# wait for another process with no deadline (`XOpenIM`, `XSetICValues`,
# `XCreateIC`, `x11rb`'s `.reply()`). The recovery layer can only rescue a
# process after the window exists, so a new call on the startup path must not
# slip in silently.
#
# The baseline is deliberately a count per file, not an allowlist of exact
# lines: moving a call inside a file is fine, adding one is not. When a new
# call is intentional, add it to the baseline in the same commit and explain
# in the message which timeout or supervisor covers it.
#
# Usage: ci/x11-sync-calls.sh

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BASELINE="$ROOT/ci/x11-sync-calls.baseline"
DIR="$ROOT/vendor/winit/src/platform_impl/linux/x11"
PATTERN='XOpenIM|XCloseIM|XGetIMValues|XSetICValues|XCreateIC|XDestroyIC|XFilterEvent|\.reply\(\)'

if [ ! -d "$DIR" ]; then
  echo "no vendored X11 backend at $DIR" >&2
  exit 1
fi

actual="$(mktemp)"
trap 'rm -f "$actual"' EXIT

grep -rE "$PATTERN" "$DIR" \
  | grep -vE ':[0-9]+:[[:space:]]*//' \
  | sed "s|^$DIR/||" \
  | cut -d: -f1 \
  | sort \
  | uniq -c \
  | sort -k2 >"$actual"

if ! diff -u "$BASELINE" "$actual"; then
  echo >&2
  echo "A new synchronous XIM/Xlib wait appeared (or an existing one moved)." >&2
  echo "Either give it a deadline/supervisor and update ci/x11-sync-calls.baseline," >&2
  echo "or do not add it. The second field freeze came from exactly this family." >&2
  exit 1
fi

echo "OK: no new synchronous XIM/Xlib waits in the vendored X11 backend"
