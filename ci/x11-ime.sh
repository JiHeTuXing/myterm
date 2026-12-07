#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} != --inside ]]; then
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    mkdir -m 700 "$work/runtime" "$work/profile"
    cc -Wall -Werror -shared -fPIC "$(dirname "$0")/slow-xim.c" -o "$work/slow-xim.so" -ldl
    timeout 100s xvfb-run -a dbus-run-session -- env XDG_CONFIG_HOME="$work/config" \
        XDG_DATA_HOME="$work/data" XDG_CACHE_HOME="$work/cache" XDG_RUNTIME_DIR="$work/runtime" \
        MYTERM_HOME="$work/profile" XMODIFIERS=@im=fcitx SHELL=/bin/sh \
        bash "$0" --inside "$(realpath "$1")" "$work"
    exit
fi

bin=$2
work=$3
app_pid=
printf 'session_encryption_prompted = true\n' >"$MYTERM_HOME/config.toml"
printf '[[session]]\nname = "test-shell"\nprotocol = "local"\n' >"$MYTERM_HOME/sessions.toml"
fcitx -D -s 0 --disable all --enable fcitx-classic-ui,fcitx-x11,fcitx-xim,fcitx-keyboard,fcitx-xkb,fcitx-xkbdbus,fcitx-dbus,fcitx-ipc >"$work/fcitx.log" 2>&1 &
ime_pid=$!
cleanup() {
    status=$?
    if (( status != 0 )); then
        ls "$work" >&2
        xwininfo -root -tree >&2
        tail -30 "$work/app.log" >&2 || true
        if [[ -n ${IME_TEST_SCREEN:-} ]]; then import -window root "$IME_TEST_SCREEN" || true; fi
    fi
    if [[ -n $app_pid ]]; then kill "$app_pid" 2>/dev/null || true; fi
    kill -CONT "$ime_pid" 2>/dev/null || true
    kill "$ime_pid" 2>/dev/null || true
}
trap cleanup EXIT

until_ready() {
    for _ in {1..100}; do if "$@"; then return 0; fi; sleep .1; done
    return 1
}
server_ready() { xprop -root XIM_SERVERS | grep -q '@server=fcitx'; }
until_ready server_ready
find_window() {
    window=$(xwininfo -root -tree | awk '/"myterm [0-9]/{print $1; exit}')
    [[ -n $window ]] && LC_ALL=C xwininfo -id "$window" | grep -q 'Map State: IsViewable'
}
start_window() {
    "$bin" "$@" >>"$work/app.log" 2>&1 &
    app_pid=$!
    until_ready find_window
    xdotool windowfocus --sync "$window"
    sleep 1
    if [[ ${1:-} == --recover ]]; then "$bin" -s test-shell; fi
    xdotool mousemove --window "$window" 750 450 click 1
    sleep 1
}
type_marker() {
    echo "Checking terminal input ($1)"
    xdotool type --clearmodifiers --delay 45 "touch $work/$1"
    xdotool key Return
    until_ready test -f "$work/$1"
}

start_window -s test-shell
type_marker healthy
pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
kill -STOP "$ime_pid"
printf 'touch %s/first_paste' "$work" | xclip -selection clipboard -i >/dev/null 2>&1
xdotool key ctrl+shift+v
sleep .5
xdotool key Return
until_ready test -f "$work/first_paste"
helper_stopped() { ! pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null; }
until_ready helper_stopped
until_ready grep -q 'disabled for this launch' "$work/app.log"
type_marker fallback
python3 -c 'print("a" * 10240, end="")' >"$work/payload"
xclip -selection clipboard -i <"$work/payload" >/dev/null 2>&1
xdotool type --clearmodifiers "stty raw -echo; head -c 204800 >$work/pasted; stty sane; touch $work/done"
xdotool key Return
until_ready test -f "$work/pasted"
for _ in {1..20}; do
    xdotool key ctrl+shift+v
    sleep .25
done
until_ready test -f "$work/done"
for _ in {1..20}; do cat "$work/payload"; done | cmp - "$work/pasted"
type_marker after_paste
kill "$app_pid"
wait "$app_pid" || true
app_pid=
start_window --recover
type_marker recovered
if pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null; then exit 1; fi
echo 'PASS: keyboard input before/after XIM failure, repeated paste, recovery startup'
kill "$app_pid"
wait "$app_pid" || true
app_pid=
kill -CONT "$ime_pid"
until_ready "$bin" --probe-ime
printf 'safe_mode = true\n' >"$MYTERM_HOME/recover.toml"
start_window --recover
type_marker safe_snapshot
helper_stopped
test ! -e "$MYTERM_HOME/recover.toml"
kill "$app_pid"
wait "$app_pid" || true
app_pid=
LD_PRELOAD="$work/slow-xim.so" start_window -s test-shell
pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
xdotool key --repeat 24 --delay 2 Shift_L
until_ready helper_stopped
type_marker slow_fallback
echo 'PASS: sustained slow helper replies fall back to working terminal input'
