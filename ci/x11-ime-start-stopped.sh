#!/usr/bin/env bash
# Acceptance case 1: the XIM server is already stopped before myterm starts.
# A window must still open and keys must reach the terminal through XKB. If the
# startup probe passes, the supervisor may keep a replacement attempt alive;
# keys remain local until it reports Ready.
set -euo pipefail

if [[ ${1:-} != --inside ]]; then
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    mkdir -m 700 "$work/runtime" "$work/profile"
    timeout 45s xvfb-run -a dbus-run-session -- env \
        XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data" \
        XDG_CACHE_HOME="$work/cache" XDG_RUNTIME_DIR="$work/runtime" \
        MYTERM_HOME="$work/profile" MYTERM_DISABLE_DAEMON=1 XMODIFIERS=@im=fcitx SHELL=/bin/sh \
        bash "$0" --inside "$(realpath "$1")" "$work"
    exit
fi

bin=$2
work=$3
app_pid=
ime_pid=
cleanup() {
    status=$?
    if (( status != 0 )); then
        tail -40 "$work/app.log" >&2 || true
        tail -20 "$work/fcitx.log" >&2 || true
    fi
    if [[ -n $app_pid ]]; then kill "$app_pid" 2>/dev/null || true; fi
    if [[ -n $ime_pid ]]; then
        kill -CONT "$ime_pid" 2>/dev/null || true
        kill "$ime_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT

printf 'session_encryption_prompted = true\n' >"$MYTERM_HOME/config.toml"
printf '[[session]]\nname = "test-shell"\nprotocol = "local"\n' >"$MYTERM_HOME/sessions.toml"

until_ready() {
    for _ in {1..100}; do if "$@"; then return 0; fi; sleep .1; done
    return 1
}
server_ready() { xprop -root XIM_SERVERS 2>/dev/null | grep -q '@server=fcitx'; }
find_window() {
    window=$(xwininfo -root -tree 2>/dev/null | awk '/"myterm [0-9]/{print $1; exit}')
    [[ -n $window ]] && LC_ALL=C xwininfo -id "$window" | grep -q 'Map State: IsViewable'
}

fcitx -D -s 0 --disable all --enable \
    fcitx-classic-ui,fcitx-x11,fcitx-xim,fcitx-keyboard,fcitx-xkb,fcitx-xkbdbus,fcitx-dbus,fcitx-ipc \
    >"$work/fcitx.log" 2>&1 &
ime_pid=$!
until_ready server_ready
until_ready fcitx-remote
sleep 1

kill -STOP "$ime_pid"
"$bin" -s test-shell >"$work/app.log" 2>&1 &
app_pid=$!
until_ready find_window
xdotool windowfocus --sync "$window"
sleep 2
xdotool mousemove --window "$window" 700 300 click 1
sleep 1
xdotool type --clearmodifiers --delay 45 "touch $work/startup_input"
xdotool key Return
until_ready test -f "$work/startup_input"

if pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null; then
    # The startup probe may still pass while the server is stopped. The
    # supervisor then keeps a replacement attempt alive, but keys must remain
    # local until it reports Ready; the retrying notice proves that state.
    until_ready grep -q 'XIM supervisor:' "$work/app.log"
else
    until_ready grep -q 'desktop input method unavailable at startup' "$work/app.log"
fi
echo 'PASS: startup with a stopped XIM server'
