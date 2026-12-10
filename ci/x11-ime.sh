#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} != --inside ]]; then
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    mkdir -m 700 "$work/runtime" "$work/profile"
    cc -Wall -Werror -shared -fPIC "$(dirname "$0")/slow-xim.c" -o "$work/slow-xim.so" -ldl
    limit=180
    if [[ ${IME_CASE:-} == soak ]]; then limit=$((${SOAK_SECONDS:-600} + 90)); fi
    if [[ ${IME_CASE:-} == startup-selection ]]; then limit=240; fi
    timeout "$limit" xvfb-run -a dbus-run-session -- env XDG_CONFIG_HOME="$work/config" \
        XDG_DATA_HOME="$work/data" XDG_CACHE_HOME="$work/cache" XDG_RUNTIME_DIR="$work/runtime" \
        MYTERM_HOME="$work/profile" MYTERM_DISABLE_DAEMON=1 XMODIFIERS=@im=fcitx SHELL=/bin/sh \
        bash "$0" --inside "$(realpath "$1")" "$work"
    exit
fi

bin=$2
work=$3
app_pid=
printf 'session_encryption_prompted = true\n' >"$MYTERM_HOME/config.toml"
printf '[[session]]\nname = "test-shell"\nprotocol = "local"\n' >"$MYTERM_HOME/sessions.toml"
addons=fcitx-classic-ui,fcitx-x11,fcitx-xim,fcitx-keyboard,fcitx-xkb,fcitx-xkbdbus,fcitx-dbus,fcitx-ipc
if [[ ${IME_CASE:-} == chinese* || ${IME_CASE:-} == recover-selection || ${IME_CASE:-} == supervisor ]]; then
    addons+=,fcitx-pinyin
    mkdir -p "$XDG_CONFIG_HOME/fcitx"
    printf '[Profile]\nEnabledIMList=fcitx-keyboard-us:True,pinyin:True\n' >"$XDG_CONFIG_HOME/fcitx/profile"
fi
server_env=()
if [[ ${IME_CASE:-} == startup-selection ]]; then
    server_env=(LD_PRELOAD="$work/slow-xim.so" DROP_XIM_SELECTION_FILE="$work/drop-selection")
fi
env "${server_env[@]}" fcitx -D -s 0 --disable all --enable "$addons" >"$work/fcitx.log" 2>&1 &
ime_pid=$!
cleanup() {
    status=$?
    if (( status != 0 )); then
        ls "$work" >&2
        xwininfo -root -tree >&2
        tail -30 "$work/app.log" >&2 || true
        if [[ -f $work/input && ${IME_CASE:-} == supervisor ]]; then od -An -tx1 "$work/input" >&2; fi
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
active_pinyin() {
    [[ $(fcitx-remote) == 2 ]] &&
        dbus-send --print-reply --dest="org.fcitx.Fcitx-${DISPLAY#:}" /inputmethod \
            org.fcitx.Fcitx.InputMethod.GetCurrentIM | grep -q 'string "pinyin"'
}
until_ready server_ready
if [[ $addons == *fcitx-pinyin && $(fcitx-remote -m pinyin) != *pinyin* ]]; then
    echo 'Private fcitx did not load the pinyin addon; install fcitx-pinyin and check its profile' >&2
    exit 1
fi
find_window() {
    window=$(xwininfo -root -tree | awk '/"myterm [0-9]/{print $1; exit}')
    [[ -n $window ]] && LC_ALL=C xwininfo -id "$window" | grep -q 'Map State: IsViewable'
}
start_window() {
    XMODIFIERS="${IME_TEST_MODIFIERS:-$XMODIFIERS}" "$bin" "$@" >>"$work/app.log" 2>&1 &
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

if [[ ${IME_CASE:-} == startup-selection ]]; then
    for attempt in $(seq "${IME_STARTS:-20}"); do
        "$bin" -s test-shell >>"$work/app.log" 2>&1 &
        app_pid=$!
        until_ready find_window
        until_ready pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
        touch "$work/drop-selection"
        until_ready test ! -e "$work/drop-selection"
        # Wait past the idle retry and check the helper survived before any
        # key can trigger a fresh key-probe selection request.
        sleep 1.2
        pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
        xdotool windowfocus --sync "$window" mousemove --window "$window" 750 450 click 1
        type_marker "startup-$attempt"
        pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
        kill "$app_pid"
        wait "$app_pid" || true
        app_pid=
    done
    if grep -Eq 'XIM helper exited|XIM supervisor:' "$work/app.log"; then exit 1; fi
    echo "PASS: ${IME_STARTS:-20} cold starts with a missed selection reply and working keyboard"
    exit
fi
if [[ ${IME_CASE:-} == recover-selection ]]; then
    start_window -s test-shell
    original_helper=$(pgrep -P "$app_pid" -f -- '--xim-helper')
    fcitx-remote -c
    xdotool type --delay 45 "stty -icanon -echo; cat >$work/recovered"
    xdotool key Return
    until_ready test -f "$work/recovered"
    # A stopped input-method process keeps owning the selection but never
    # answers the key probe. The helper must suspend instead of disabling the
    # launch.
    kill -STOP "$ime_pid"
    xdotool key a
    python3 - "$work/recovered" <<'PY'
import pathlib, sys, time

output = pathlib.Path(sys.argv[1])
deadline = time.monotonic() + 8
while output.read_bytes() != b'a':
    if time.monotonic() >= deadline:
        sys.exit(f'expected local replay of a, got {output.read_bytes()!r}')
    time.sleep(.01)
PY
    pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
    if grep -q 'XIM supervisor:' "$work/app.log"; then
        echo 'selection timeout disabled the launch instead of suspending XIM' >&2
        exit 1
    fi
    until_ready grep -q 'using local input until the server answers' "$work/app.log"
    xdotool key b
    python3 - "$work/recovered" <<'PY'
import pathlib, sys, time

output = pathlib.Path(sys.argv[1])
deadline = time.monotonic() + 5
while output.read_bytes() != b'ab':
    if time.monotonic() >= deadline:
        sys.exit(f'expected ab while suspended, got {output.read_bytes()!r}')
    time.sleep(.01)
PY
    kill -CONT "$ime_pid"
    until_ready grep -q 'resuming desktop input' "$work/app.log"
    fcitx-remote -s pinyin
    fcitx-remote -o
    until_ready active_pinyin || { echo 'Private fcitx did not activate pinyin after recovery' >&2; exit 1; }
    xdotool type --delay 45 nihao
    xdotool key space
    python3 - "$work/recovered" <<'PY'
import pathlib, sys, time

output = pathlib.Path(sys.argv[1])
expected = 'ab你好'.encode()
deadline = time.monotonic() + 8
while output.read_bytes() != expected:
    if time.monotonic() >= deadline:
        sys.exit(f'expected {expected!r} after recovery, got {output.read_bytes()!r}')
    time.sleep(.01)
PY
    test "$(pgrep -P "$app_pid" -f -- '--xim-helper')" = "$original_helper"
    echo 'PASS: key probe timeout suspended XIM and recovered without relaunching'
    exit
fi
start_window -s test-shell
if [[ ${IME_CASE:-} == supervisor ]]; then
    fcitx-remote -c
    xdotool type --delay 45 "stty -icanon -echo; cat >$work/input"
    xdotool key Return
    until_ready test -f "$work/input"
    expected=
    exact_input() { printf '%s' "$expected" | cmp -s - "$work/input"; }
    restorations=0
    restored() { [[ $(grep -c 'XIM supervisor: desktop input restored' "$work/app.log") -ge $restorations ]]; }
    wait_restored() { for _ in {1..300}; do if restored; then return 0; fi; sleep .1; done; return 1; }
    for fault in crash timeout owner; do
        helper=$(pgrep -P "$app_pid" -f -- '--xim-helper')
        case $fault in
            crash) kill -KILL "$helper" ;;
            timeout) kill -STOP "$helper" ;;
            owner)
                kill -KILL "$ime_pid"
                wait "$ime_pid" || true
                until_ready test ! -e "/proc/$helper"
                ;;
        esac
        xdotool type --delay 2 abcdef
        expected+=abcdef
        until_ready exact_input
        if [[ $fault == timeout ]]; then
            until_ready grep -q 'XIM supervisor: key reply timeout' "$work/app.log"
        elif [[ $fault == owner ]]; then
            fcitx -D -s 0 --disable all --enable "$addons" >>"$work/fcitx.log" 2>&1 &
            ime_pid=$!
            until_ready server_ready
        fi
        restorations=$((restorations + 1))
        wait_restored
        test ! -e "/proc/$helper"
        pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
        fcitx-remote -s pinyin
        fcitx-remote -o
        until_ready active_pinyin
        xdotool type --delay 45 nihao
        xdotool key space
        expected+=你好
        until_ready exact_input
        fcitx-remote -c
        echo "PASS: $fault recovered in the same terminal with exact local input and Chinese commit"
    done
    exit
fi
if [[ ${IME_CASE:-} == latency ]]; then
    fcitx-remote -c
    xdotool type --delay 45 "stty -icanon -echo; cat >$work/input"
    xdotool key Return
    until_ready test -f "$work/input"
    python3 - "$work/input" <<'PY'
import pathlib, subprocess, sys, time

output = pathlib.Path(sys.argv[1])
def wait_for(expected):
    deadline = time.monotonic() + 5
    while output.read_bytes() != expected:
        if time.monotonic() >= deadline:
            sys.exit('timed out or received incorrect PTY input')
        time.sleep(.001)

samples = []
expected = b''
for char in 'abcdefghijklmnopqrst':
    start = time.monotonic()
    subprocess.run(['xdotool', 'keydown', char], check=True)
    expected += char.encode()
    wait_for(expected)
    samples.append((time.monotonic() - start) * 1000)
    subprocess.run(['xdotool', 'keyup', char], check=True)
start = time.monotonic()
subprocess.run(['xdotool', 'type', '--delay', '0', expected.decode()], check=True)
wait_for(expected * 2)
print(f'20 keydowns to local PTY: p95={sorted(samples)[18]:.1f} ms; '
      f'20-key burst={(time.monotonic() - start) * 1000:.1f} ms')
PY
    if [[ ${IME_TEST_MODIFIERS:-$XMODIFIERS} == @im=fcitx ]]; then
        pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
    fi
    exit
fi
if [[ ${IME_CASE:-} == chinese* ]]; then
    fcitx-remote -c
    if [[ $IME_CASE == chinese-latency ]]; then
        xdotool type --delay 45 "stty -icanon -echo; cat >$work/chinese"
    else
        xdotool type --delay 45 "cat >$work/chinese"
    fi
    xdotool key Return
    until_ready test -f "$work/chinese"
    fcitx-remote -s pinyin
    fcitx-remote -o
    until_ready active_pinyin || { echo 'Private fcitx did not activate pinyin' >&2; exit 1; }
    if [[ $IME_CASE == chinese-latency ]]; then
        python3 - "$work/chinese" <<'PY'
import pathlib, subprocess, sys, time

output = pathlib.Path(sys.argv[1])
samples = []
for count in range(1, 21):
    subprocess.run(['xdotool', 'type', '--delay', '20', 'nihao'], check=True)
    start = time.monotonic()
    subprocess.run(['xdotool', 'key', 'space'], check=True)
    while output.read_bytes() != '你好'.encode() * count:
        if time.monotonic() - start >= 5:
            sys.exit('timed out or received incorrect Chinese commit')
        time.sleep(.001)
    samples.append((time.monotonic() - start) * 1000)
print(f'20 candidate selections to local PTY: p95={sorted(samples)[18]:.1f} ms')
PY
        pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
        exit
    fi
    xdotool type --delay 100 nihao
    xdotool key space
    sleep .3
    xdotool key Return
    until_ready test -s "$work/chinese"
    printf '你好\n' | cmp - "$work/chinese"
    pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
    echo 'PASS: pinyin composition committed the expected UTF-8 bytes'
    xdotool type --delay 100 nihao
    sleep .25
    kill -STOP "$ime_pid"
    xdotool type --delay 35 firstkey
    xdotool key Return
    exact_fallback() { printf '你好\nfirstkey\n' | cmp -s - "$work/chinese"; }
    until_ready exact_fallback
    echo 'PASS: fallback kept the first key after fcitx stopped during preedit'
    exit
fi
if [[ ${IME_CASE:-} == soak ]]; then
    duration=${SOAK_SECONDS:-600}
    [[ $duration =~ ^[1-9][0-9]*$ ]]
    xdotool type --delay 45 "stty -icanon -echo; cat >$work/input"
    xdotool key Return
    until_ready test -f "$work/input"
    : >"$work/expected"
    python3 -c 'print("abcdefghij" * 1024, end="")' >"$work/payload"
    fd_count() { ls "/proc/$app_pid/fd" | wc -l; }
    threads() { awk '/^Threads:/ {print $2}' "/proc/$app_pid/status"; }
    rss() { awk '/^VmRSS:/ {print $2}' "/proc/$app_pid/status"; }
    sleep 2
    fds=$(fd_count); workers=$(threads); initial_rss=$(rss)
    start=$SECONDS; next_key=0; next_focus=30; next_paste=0; next_pause=120
    while (( SECONDS - start < duration )); do
        now=$((SECONDS - start))
        xdotool mousemove --window "$window" "$((740 + now % 20))" 450
        if (( now >= next_key )); then
            xdotool type --delay 45 "line$now"; xdotool key Return
            printf 'line%s\n' "$now" >>"$work/expected"
            until_ready cmp -s "$work/expected" "$work/input"
            next_key=$((now + 10))
        fi
        if (( now >= next_paste )); then
            xclip -selection clipboard -i <"$work/payload" >/dev/null 2>&1
            xdotool key ctrl+shift+v
            cat "$work/payload" >>"$work/expected"
            until_ready cmp -s "$work/expected" "$work/input"
            xdotool key Return
            printf '\n' >>"$work/expected"
            until_ready cmp -s "$work/expected" "$work/input"
            next_paste=$((now + 60))
        fi
        if (( now >= next_focus )); then
            xdotool windowfocus "$(xwininfo -root | awk '/Window id:/{print $4; exit}')"
            xdotool windowfocus --sync "$window"
            xdotool mousemove --window "$window" 750 450 click 1
            next_focus=$((now + 30))
        fi
        if (( now >= next_pause )); then
            kill -STOP "$ime_pid"; sleep .1; kill -CONT "$ime_pid"; next_pause=$((now + 120))
        fi
        kill -0 "$app_pid"
        [[ -z $(find "$MYTERM_HOME" -name 'stall-*.txt' -print -quit) ]]
        sleep 1
    done
    until_ready cmp -s "$work/expected" "$work/input"
    (( $(fd_count) <= fds + 4 && $(threads) <= workers + 2 && $(rss) <= initial_rss * 110 / 100 ))
    echo "PASS: $duration seconds of XIM soak"
    exit
fi
type_marker healthy
pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
xmessage -title myterm-focus-peer -buttons OK:0 -geometry 200x80+900+0 focus >/dev/null 2>&1 &
focus_pid=$!
find_peer() { focus_peer=$(xdotool search --onlyvisible --name '^myterm-focus-peer$'); }
until_ready find_peer
xdotool windowfocus --sync "$window"
xdotool type --delay 45 "cat >$work/refocused"
xdotool key Return
until_ready test -f "$work/refocused"
for _ in {1..3}; do
    xdotool windowfocus --sync "$focus_peer" key x windowfocus --sync "$window" key b
    sleep .1
done
xdotool key Return ctrl+d
expected_focus_input() { printf 'bbb\n' | cmp -s - "$work/refocused"; }
until_ready expected_focus_input
kill "$focus_pid"
echo 'PASS: focus transitions preserved the first key without cross-window input'
kill -STOP "$ime_pid"
printf 'touch %s/first_paste' "$work" | xclip -selection clipboard -i >/dev/null 2>&1
xdotool key ctrl+shift+v
sleep .5
xdotool key Return
until_ready test -f "$work/first_paste"
helper_stopped() { ! pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null; }
# A stopped fcitx can either suspend the helper (the recover-selection case
# proves that path deterministically) or exceed the UI's AwaitServer deadline
# on a slower machine. Both must keep the terminal usable.
until_ready grep -Eq 'using local input until the server answers|XIM supervisor:' "$work/app.log"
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
if pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null; then
    # The startup probe can pass while fcitx is stopped. The supervisor may
    # then keep retrying; keys must still be local.
    until_ready grep -q 'XIM supervisor:' "$work/app.log"
fi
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
SLOW_XIM_USEC=60000 LD_PRELOAD="$work/slow-xim.so" start_window -s test-shell
pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
xdotool type --delay 30 "cat >$work/slow_input"
xdotool key Return
expected=$(printf 'abcdefghij%.0s' {1..20})
xdotool type --delay 150 "$expected"
xdotool key Return
xdotool key ctrl+d
for _ in {1..450}; do [[ -s "$work/slow_input" ]] && break; sleep .1; done
test "$(cat "$work/slow_input")" = "$expected"
pgrep -P "$app_pid" -f -- '--xim-helper' >/dev/null
kill "$app_pid"
wait "$app_pid" || true
app_pid=
SLOW_XIM_USEC=600000 LD_PRELOAD="$work/slow-xim.so" start_window -s test-shell
slow_helper=$(pgrep -P "$app_pid" -f -- '--xim-helper')
xdotool type --delay 2 "echo abcdefghijklmnopqrstuvwx >$work/replayed"
xdotool key Return
until_ready test -s "$work/replayed"
test "$(cat "$work/replayed")" = abcdefghijklmnopqrstuvwx
until_ready test ! -e "/proc/$slow_helper"
kill "$app_pid"
wait "$app_pid" || true
app_pid=
start_window -s test-shell
idle_helper=$(pgrep -P "$app_pid" -f -- '--xim-helper')
kill -KILL "$ime_pid"
until_ready test ! -e "/proc/$idle_helper"
type_marker idle_exit
echo 'PASS: slow input, ordered timeout replay and idle server exit'
