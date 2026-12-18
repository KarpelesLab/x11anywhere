#!/usr/bin/env bash
# Assertions for the X11 apps CI jobs (macOS / Windows Cygwin).
#
# Everything is read back through the x11anywhere display itself
# (xwininfo / xprop / xwd), not through native screenshots, so it tests
# what X clients see.
#
#   x11_app_check.sh start TAG COMMAND [ARGS...]
#       Launch COMMAND in the background; its pid goes to $OUT_DIR/TAG.pid
#       and its stdout+stderr to $OUT_DIR/TAG.log.
#   x11_app_check.sh check TAG INSTANCE [WxH]
#       Assert the app is still running, printed no "X Error", the server
#       is alive and answering, and a top-level window whose WM_CLASS
#       instance is INSTANCE is viewable, has sane geometry (exactly WxH
#       when given; cellsCOLSxROWS for a terminal of character cells) and
#       has non-blank content (xwd + xwd_colors.py).
#   x11_app_check.sh stop TAG
#       Kill the app, then assert the server survived its disconnect.
#   x11_app_check.sh run TAG INSTANCE WxH|- COMMAND [ARGS...]
#       start, wait $SETTLE seconds, check, stop.
#   x11_app_check.sh suite LIST_FILE
#       `run` every line of LIST_FILE: "TAG INSTANCE WxH|- COMMAND ARGS..."
#       (COMMAND ARGS are shell-quoted; INSTANCE is an extended regex, so a
#       name with spaces is written with "."). A TAG starting with "?" marks an
#       optional app, skipped when its binary is not installed; a missing
#       required app is a failure. Blank lines and # comments are ignored.
#   x11_app_check.sh logs SERVER_LOG...
#       Fail if a server log holds a panic.
#
# Environment: DISPLAY (the x11anywhere display), OUT_DIR, SETTLE
# (seconds, default 5), PYTHON (default python3), and either SERVER_PID
# (a pid `kill -0` can see) or SERVER_WINPID (a native Windows pid,
# checked with tasklist from Cygwin).

set -u

OUT_DIR=${OUT_DIR:-xorg_apps_output}
SETTLE=${SETTLE:-5}
PYTHON=${PYTHON:-python3}
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$OUT_DIR"

FAILED=0
fail() {
    echo "::error::$*"
    FAILED=1
}

# Run a command with a time limit (no coreutils `timeout` on macOS)
run_limited() {
    local limit=$1
    shift
    "$@" &
    local pid=$!
    # The watchdog must not hold the caller's stdout: $(run_limited ...)
    # would otherwise wait for its sleep to end
    (
        sleep "$limit"
        kill "$pid" 2>/dev/null
    ) </dev/null >/dev/null 2>&1 &
    local watchdog=$!
    wait "$pid"
    local status=$?
    kill "$watchdog" 2>/dev/null
    wait "$watchdog" 2>/dev/null
    return $status
}

server_alive() {
    if [ -n "${SERVER_WINPID:-}" ]; then
        if ! "$(cygpath -S)/tasklist.exe" /FI "PID eq $SERVER_WINPID" /NH 2>/dev/null | grep -qi x11anywhere; then
            fail "x11anywhere server (pid $SERVER_WINPID) is no longer running"
            return 1
        fi
    elif [ -n "${SERVER_PID:-}" ]; then
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            fail "x11anywhere server (pid $SERVER_PID) is no longer running"
            return 1
        fi
    fi
    if ! run_limited 15 xwininfo -root >/dev/null 2>&1; then
        fail "x11anywhere server on $DISPLAY does not answer xwininfo -root"
        return 1
    fi
    return 0
}

app_pid() {
    cat "$OUT_DIR/$1.pid" 2>/dev/null
}

show_app_log() {
    if [ -s "$OUT_DIR/$1.log" ]; then
        echo "--- output of $1 ---"
        cat "$OUT_DIR/$1.log"
        echo "--- end of $1 output ---"
    fi
}

check_x_errors() {
    if grep -q "X Error" "$OUT_DIR/$1.log" 2>/dev/null; then
        fail "$1 reported X protocol errors"
        show_app_log "$1"
    fi
}

cmd_start() {
    local tag=$1
    shift
    echo "Starting $tag: $*"
    "$@" </dev/null >"$OUT_DIR/$tag.log" 2>&1 &
    echo $! >"$OUT_DIR/$tag.pid"
}

# Print the id of the first window whose WM_CLASS instance (or, for apps
# that set no class hint, WM_NAME) is $1
find_window() {
    # xwininfo -tree lines: 0x400001 "name": ("instance" "Class")  WxH+X+Y  +X+Y
    run_limited 15 xwininfo -root -tree 2>/dev/null |
        grep -E "^ +0x[0-9a-fA-F]+ (\"$1\": |.*\(\"$1\" )" |
        head -n 1 | awk '{print $1}'
}

info_field() {
    # Value after "Label:" in xwininfo output
    sed -n "s/^ *$1: *//p" | head -n 1
}

cmd_check() {
    local tag=$1 instance=$2 want_size=${3:--}
    local pid
    pid=$(app_pid "$tag")
    echo "=== Checking $tag (pid $pid, window \"$instance\") ==="

    if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then
        fail "$tag exited before the check (crashed or disconnected)"
        show_app_log "$tag"
        server_alive
        return
    fi
    check_x_errors "$tag"
    server_alive || return

    local win="" i
    for i in 1 2 3 4 5 6 7 8 9 10; do
        win=$(find_window "$instance")
        [ -n "$win" ] && break
        sleep 1
    done
    if [ -z "$win" ]; then
        fail "no top-level window with WM_CLASS instance \"$instance\" for $tag"
        run_limited 15 xwininfo -root -tree || true
        return
    fi

    local info root map w h x y sw sh
    info=$(run_limited 15 xwininfo -id "$win" 2>&1)
    root=$(run_limited 15 xwininfo -root 2>&1)
    echo "$info"
    map=$(echo "$info" | info_field "Map State")
    w=$(echo "$info" | info_field "Width")
    h=$(echo "$info" | info_field "Height")
    x=$(echo "$info" | info_field "Absolute upper-left X")
    y=$(echo "$info" | info_field "Absolute upper-left Y")
    sw=$(echo "$root" | info_field "Width")
    sh=$(echo "$root" | info_field "Height")

    if [ "$map" != "IsViewable" ]; then
        fail "$tag window $win map state is '$map', expected IsViewable"
    fi
    case "$w$h$x$y$sw$sh" in
    *[!0-9-]* | "")
        fail "could not parse geometry of $tag window $win"
        return
        ;;
    esac
    # Windows may legitimately be larger than a small CI screen; a size
    # outside 20..4096 means broken geometry (e.g. bad font metrics)
    if [ "$w" -lt 20 ] || [ "$h" -lt 20 ] || [ "$w" -gt 4096 ] || [ "$h" -gt 4096 ]; then
        fail "$tag window size ${w}x${h} is not sane"
    fi
    if [ "$x" -lt 0 ] || [ "$y" -lt 0 ] || [ "$x" -ge "$sw" ] || [ "$y" -ge "$sh" ]; then
        fail "$tag window origin +${x}+${y} is not on the ${sw}x${sh} screen"
    fi
    case "$want_size" in
    -) ;;
    cells*)
        # cellsCOLSxROWS: a terminal of COLSxROWS character cells and
        # 2-pixel inner borders, whose cells are narrower than tall
        local cols rows cw ch
        cols=${want_size#cells}
        rows=${cols#*x}
        cols=${cols%x*}
        cw=$(((w - 4) / cols))
        ch=$(((h - 4) / rows))
        if [ $((cw * cols + 4)) != "$w" ] || [ $((ch * rows + 4)) != "$h" ] ||
            [ "$cw" -lt 3 ] || [ "$cw" -gt "$ch" ]; then
            fail "$tag window ${w}x${h} is not ${cols}x${rows} character cells (cell ${cw}x${ch})"
        fi
        ;;
    *)
        if [ "${w}x${h}" != "$want_size" ]; then
            fail "$tag window is ${w}x${h}, requested ${want_size}"
        fi
        ;;
    esac

    local props
    props=$(run_limited 15 xprop -id "$win" WM_CLASS WM_NAME 2>&1)
    echo "$props"
    if ! echo "$props" | grep -qE "WM_(CLASS|NAME)\(STRING\) = \"$instance\""; then
        fail "xprop WM_CLASS / WM_NAME of $tag window $win does not name \"$instance\""
    fi

    local dump="$OUT_DIR/$tag.xwd"
    if ! run_limited 30 xwd -silent -id "$win" -out "$dump"; then
        fail "xwd could not read back $tag window $win"
    elif ! "$PYTHON" "$SCRIPT_DIR/xwd_colors.py" --png "$OUT_DIR/$tag.png" "$dump"; then
        fail "$tag window content is blank"
    fi
    check_x_errors "$tag"
}

cmd_stop() {
    local tag=$1 pid
    pid=$(app_pid "$tag")
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null
        for _ in 1 2 3 4 5; do
            kill -0 "$pid" 2>/dev/null || break
            sleep 1
        done
        kill -9 "$pid" 2>/dev/null
    fi
    # Give the server a moment to process the disconnect
    sleep 1
    check_x_errors "$tag"
    server_alive
}

cmd_suite() {
    local tag instance size cmd bin optional
    while read -r tag instance size cmd; do
        case "$tag" in "" | "#"*) continue ;; esac
        optional=0
        case "$tag" in "?"*)
            optional=1
            tag=${tag#?}
            ;;
        esac
        eval "set -- $cmd"
        bin=$1
        if ! command -v "$bin" >/dev/null 2>&1; then
            if [ $optional = 1 ]; then
                echo "=== Skipping $tag: $bin is not installed ==="
            else
                fail "$tag: required app $bin is not installed"
            fi
            continue
        fi
        cmd_start "$tag" "$@"
        sleep "$SETTLE"
        cmd_check "$tag" "$instance" "$size"
        cmd_stop "$tag"
    done <"$1"
}

cmd_logs() {
    local log
    for log in "$@"; do
        [ -f "$log" ] || continue
        if grep -n "panicked" "$log"; then
            fail "x11anywhere panicked (see $log)"
        fi
    done
}

action=${1:-}
[ $# -gt 0 ] && shift
case "$action" in
start) cmd_start "$@" ;;
check) cmd_check "$@" ;;
stop) cmd_stop "$@" ;;
run)
    tag=$1 instance=$2 size=$3
    shift 3
    cmd_start "$tag" "$@"
    sleep "$SETTLE"
    cmd_check "$tag" "$instance" "$size"
    cmd_stop "$tag"
    ;;
suite) cmd_suite "$@" ;;
logs) cmd_logs "$@" ;;
*)
    sed -n '2,31p' "$0"
    exit 2
    ;;
esac
exit $FAILED
