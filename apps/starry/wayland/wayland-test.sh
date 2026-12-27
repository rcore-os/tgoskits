#!/bin/sh
set -u

# Portable Wayland/Weston scenario test.
#
# The same script runs as the StarryOS guest gate and as a reference suite on
# a Linux host.  StarryOS uses the DRM/pixman backend and must expose the
# virtio-GPU and evdev devices; a host without /dev/dri/card0 can opt into the
# headless backend with WAYLAND_TEST_ALLOW_HEADLESS=1.
#
# Every scenario is a POSIX shell function run by run_case so one broken
# protocol path does not hide the result of the remaining paths.

WORKDIR="/tmp/wayland-test-$$"
RUNTIME_DIR="$WORKDIR/runtime"
WESTON_LOG="$WORKDIR/weston.log"
CLIENT_PIDS=""
WESTON_PID=""
LAST_CLIENT_PID=""
WAYLAND_DISPLAY=""
BACKEND=""
RENDERER="pixman"
TEST_BACKEND_KIND=""
TEST_DONE=0
PASS=0
FAIL=0
SKIP=0

say() {
    printf '%s\n' "$*"
}

fatal() {
    say "WAYLAND_TEST_FAILED: $*"
    say "WAYLAND_TEST_RESULT FAILED"
    say "WAYLAND_TEST_FAILED"
    TEST_DONE=1
    exit 1
}

cleanup() {
    for pid in $CLIENT_PIDS $WESTON_PID; do
        kill "$pid" 2>/dev/null || true
    done
    if [ -n "$CLIENT_PIDS$WESTON_PID" ]; then
        sleep 1
    fi
    for pid in $CLIENT_PIDS $WESTON_PID; do
        kill -9 "$pid" 2>/dev/null || true
    done
    for pid in $CLIENT_PIDS $WESTON_PID; do
        wait "$pid" 2>/dev/null || true
    done
    rm -rf "$WORKDIR"
}

on_exit() {
    rc=$?
    cleanup
    if [ "$TEST_DONE" -ne 1 ]; then
        say "WAYLAND_TEST_RESULT FAILED"
        say "WAYLAND_TEST_FAILED"
    fi
    exit "$rc"
}
trap on_exit EXIT INT TERM

run_with_timeout() {
    timeout_secs="$1"
    shift

    if command -v timeout >/dev/null 2>&1; then
        timeout "$timeout_secs" "$@"
        return $?
    fi

    "$@" &
    cmd_pid=$!
    elapsed=0
    while kill -0 "$cmd_pid" 2>/dev/null; do
        if [ "$elapsed" -ge "$timeout_secs" ]; then
            kill "$cmd_pid" >/dev/null 2>&1 || true
            sleep 1
            kill -9 "$cmd_pid" >/dev/null 2>&1 || true
            wait "$cmd_pid" >/dev/null 2>&1 || true
            return 124
        fi
        sleep 1
        elapsed=$((elapsed + 1))
    done
    wait "$cmd_pid"
}

# Wait for a background process and force-kill it if it outlives the budget.
wait_pid_exit() {
    pid="$1"
    timeout_secs="$2"
    marker="$WORKDIR/watchdog.$pid"
    rm -f "$marker"

    (
        sleep "$timeout_secs"
        if kill -0 "$pid" 2>/dev/null; then
            : > "$marker"
            kill -9 "$pid" 2>/dev/null || true
        fi
    ) &
    watchdog_pid=$!

    wait "$pid" 2>/dev/null
    status=$?
    kill "$watchdog_pid" 2>/dev/null || true
    wait "$watchdog_pid" 2>/dev/null || true

    if [ -e "$marker" ]; then
        rm -f "$marker"
        return 124
    fi
    return "$status"
}

write_apk_repositories() {
    mirror="$1"
    branch="$(sed -n 's#.*/\(v[0-9][0-9.]*\)/main#\1#p' /etc/apk/repositories 2>/dev/null | head -n 1)"
    if [ -z "$branch" ]; then
        branch="v3.23"
    fi

    cat >/etc/apk/repositories <<EOF
${mirror}/${branch}/main
${mirror}/${branch}/community
EOF
}

install_weston_packages() {
    mirrors="
https://dl-cdn.alpinelinux.org/alpine
https://mirrors.tuna.tsinghua.edu.cn/alpine
https://mirrors.aliyun.com/alpine
https://mirrors.cernet.edu.cn/alpine
https://mirrors.huaweicloud.com/alpine
"

    if [ -n "${STARRY_APK_MIRROR:-}" ]; then
        mirrors="${STARRY_APK_MIRROR}
${mirrors}"
    fi

    set -- /usr/local/wayland-apks/*/*/*.apk
    if [ -e "$1" ]; then
        say "WAYLAND_PREP installing prefetched APKs from /usr/local/wayland-apks"
        # Authenticate every index and payload before any install script runs.
        run_with_timeout 420 apk verify --no-network \
            /usr/local/wayland-apks/*/*/APKINDEX.tar.gz "$@" || return 1
        run_with_timeout 420 apk add --no-network \
            --repositories-file /usr/local/wayland-apks/repositories \
            weston weston-backend-drm weston-shell-desktop weston-clients wayland-utils || return 1
        say "WAYLAND_PREP prefetched APKs installed"
        return 0
    fi

    for mirror in $mirrors; do
        say "WAYLAND_PREP trying apk mirror: $mirror"
        write_apk_repositories "$mirror"
        for attempt in 1 2; do
            say "WAYLAND_PREP apk add attempt $attempt via $mirror"
            run_with_timeout 240 apk add --no-cache \
                weston weston-backend-drm weston-shell-desktop weston-clients wayland-utils
            rc=$?
            if [ "$rc" -eq 0 ]; then
                return 0
            fi
            say "WAYLAND_PREP apk add failed via $mirror attempt $attempt rc=$rc"
            rm -rf /var/cache/apk/* 2>/dev/null || true
            sleep 2
        done
    done

    return 1
}

ensure_wayland_tools() {
    if command -v weston >/dev/null 2>&1 &&
        command -v wayland-info >/dev/null 2>&1 &&
        command -v weston-simple-shm >/dev/null 2>&1 &&
        command -v weston-subsurfaces >/dev/null 2>&1 &&
        command -v weston-simple-damage >/dev/null 2>&1; then
        return 0
    fi

    if command -v apk >/dev/null 2>&1; then
        install_weston_packages || return 1
    else
        say "ERROR: weston/wayland clients are missing"
        say "on Ubuntu run: sudo apt-get install -y weston wayland-utils"
        return 1
    fi

    for tool in weston wayland-info weston-simple-shm weston-subsurfaces weston-simple-damage; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            say "ERROR: required Wayland tool is still missing: $tool"
            return 1
        fi
    done
    return 0
}

choose_backend() {
    if [ -n "${WAYLAND_TEST_BACKEND:-}" ]; then
        BACKEND="$WAYLAND_TEST_BACKEND"
    elif [ -e /dev/dri/card0 ] && [ -r /dev/dri/card0 ] && [ -w /dev/dri/card0 ]; then
        BACKEND="drm-backend.so"
    elif [ "${WAYLAND_TEST_ALLOW_HEADLESS:-0}" = "1" ]; then
        BACKEND="headless-backend.so"
    else
        say "ERROR: /dev/dri/card0 is missing or not accessible"
        say "set WAYLAND_TEST_ALLOW_HEADLESS=1 only for a host smoke run"
        return 1
    fi

    case "$BACKEND" in
        *drm*) TEST_BACKEND_KIND="drm" ;;
        *) TEST_BACKEND_KIND="headless" ;;
    esac

    if [ "$TEST_BACKEND_KIND" = "drm" ] && [ ! -e /dev/dri/card0 ]; then
        say "ERROR: DRM backend selected but /dev/dri/card0 is missing"
        return 1
    fi

    RENDERER="${WAYLAND_TEST_RENDERER:-pixman}"
    return 0
}

start_compositor() {
    mkdir -p "$RUNTIME_DIR" || return 1
    chmod 0700 "$RUNTIME_DIR" || return 1
    rm -f "$RUNTIME_DIR"/wayland-* 2>/dev/null || true
    : > "$WESTON_LOG"

    if [ "$TEST_BACKEND_KIND" = "drm" ]; then
        XDG_RUNTIME_DIR="$RUNTIME_DIR" LIBSEAT_BACKEND=noop \
            "$WESTON_BIN" --backend="$BACKEND" --renderer="$RENDERER" \
            --no-config --idle-time=0 --log="$WESTON_LOG" &
    else
        XDG_RUNTIME_DIR="$RUNTIME_DIR" \
            "$WESTON_BIN" --backend="$BACKEND" --renderer="$RENDERER" \
            --no-config --idle-time=0 --log="$WESTON_LOG" &
    fi
    WESTON_PID=$!

    waited=0
    while [ "$waited" -lt "${WAYLAND_TEST_START_TIMEOUT:-45}" ]; do
        if ! kill -0 "$WESTON_PID" 2>/dev/null; then
            say "WAYLAND_STAGE weston exited before creating a Wayland socket"
            tail -n 60 "$WESTON_LOG" 2>/dev/null || true
            return 1
        fi
        for sock in "$RUNTIME_DIR"/wayland-*; do
            if [ -S "$sock" ]; then
                WAYLAND_DISPLAY="${sock##*/}"
                say "WAYLAND_STAGE compositor ready: backend=$BACKEND renderer=$RENDERER socket=$WAYLAND_DISPLAY"
                return 0
            fi
        done
        sleep 1
        waited=$((waited + 1))
    done

    say "WAYLAND_STAGE weston did not create a Wayland socket within ${WAYLAND_TEST_START_TIMEOUT:-45}s"
    tail -n 60 "$WESTON_LOG" 2>/dev/null || true
    return 1
}

stop_compositor() {
    pid="$WESTON_PID"
    if [ -z "$pid" ]; then
        return 0
    fi
    kill "$pid" 2>/dev/null || true
    wait_pid_exit "$pid" 10 || true
    WESTON_PID=""
}

start_client() {
    client_name="$1"
    shift
    client_log="$WORKDIR/client-$client_name.log"
    : > "$client_log"
    XDG_RUNTIME_DIR="$RUNTIME_DIR" WAYLAND_DISPLAY="$WAYLAND_DISPLAY" \
        "$@" >"$client_log" 2>&1 &
    LAST_CLIENT_PID=$!
    CLIENT_PIDS="$CLIENT_PIDS $LAST_CLIENT_PID"
}

stop_client() {
    pid="$1"
    kill "$pid" 2>/dev/null || true
    wait_pid_exit "$pid" 5 || true
}

wait_client_alive() {
    pid="$1"
    secs="$2"
    client_name="$3"
    waited=0
    while [ "$waited" -lt "$secs" ]; do
        if ! kill -0 "$pid" 2>/dev/null; then
            say "WAYLAND_STAGE client $client_name exited early"
            tail -n 30 "$WORKDIR/client-$client_name.log" 2>/dev/null || true
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if ! kill -0 "$pid" 2>/dev/null; then
        say "WAYLAND_STAGE client $client_name exited early"
        tail -n 30 "$WORKDIR/client-$client_name.log" 2>/dev/null || true
        return 1
    fi
    say "WAYLAND_STAGE client $client_name is alive"
    return 0
}

run_client_case() {
    client_case_name="$1"
    shift
    start_client "$client_case_name" "$@"
    pid="$LAST_CLIENT_PID"
    if wait_client_alive "$pid" "${WAYLAND_TEST_CLIENT_SECONDS:-3}" "$client_case_name"; then
        stop_client "$pid"
        return 0
    fi
    stop_client "$pid"
    return 1
}

run_wayland_info() {
    out="$1"
    if ! run_with_timeout 30 env \
        XDG_RUNTIME_DIR="$RUNTIME_DIR" WAYLAND_DISPLAY="$WAYLAND_DISPLAY" \
        "$WAYLAND_INFO_BIN" >"$out" 2>&1; then
        say "WAYLAND_STAGE wayland-info failed"
        tail -n 30 "$out" 2>/dev/null || true
        return 1
    fi
    return 0
}

case_compositor_socket() {
    sock="$RUNTIME_DIR/$WAYLAND_DISPLAY"
    case "$WAYLAND_DISPLAY" in
        wayland-*) ;;
        *) say "unexpected Wayland display name: $WAYLAND_DISPLAY"; return 1 ;;
    esac
    if [ ! -S "$sock" ]; then
        say "socket missing: $sock"
        return 1
    fi
    if [ ! -r "$sock" ] || [ ! -w "$sock" ]; then
        say "socket is not readable/writable: $sock"
        return 1
    fi
    say "socket present: $sock"
    return 0
}

case_compositor_globals() {
    out="$WORKDIR/wayland-info.txt"
    run_wayland_info "$out" || return 1
    for iface in wl_compositor wl_shm wl_subcompositor xdg_wm_base; do
        if ! grep -q "$iface" "$out"; then
            say "missing Wayland global: $iface"
            return 1
        fi
    done
    if [ "$TEST_BACKEND_KIND" = "drm" ]; then
        for iface in wl_seat wl_output; do
            if ! grep -q "$iface" "$out"; then
                say "missing Wayland global on DRM backend: $iface"
                return 1
            fi
        done
    fi
    say "core Wayland globals advertised"
    return 0
}

case_shm_client() {
    run_client_case shm "$SIMPLE_SHM_BIN"
}

case_subsurface_client() {
    run_client_case subsurfaces "$SUBSURFACE_BIN"
}

case_damage_client() {
    run_client_case damage "$DAMAGE_BIN"
}

case_multiple_clients() {
    start_client multi-shm "$SIMPLE_SHM_BIN"
    pid_shm="$LAST_CLIENT_PID"
    start_client multi-damage "$DAMAGE_BIN"
    pid_damage="$LAST_CLIENT_PID"
    start_client multi-subsurfaces "$SUBSURFACE_BIN"
    pid_subsurfaces="$LAST_CLIENT_PID"

    result=0
    if ! wait_client_alive "$pid_shm" "${WAYLAND_TEST_CLIENT_SECONDS:-3}" multi-shm; then
        result=1
    fi
    if ! wait_client_alive "$pid_damage" "${WAYLAND_TEST_CLIENT_SECONDS:-3}" multi-damage; then
        result=1
    fi
    if ! wait_client_alive "$pid_subsurfaces" "${WAYLAND_TEST_CLIENT_SECONDS:-3}" multi-subsurfaces; then
        result=1
    fi

    stop_client "$pid_shm"
    stop_client "$pid_damage"
    stop_client "$pid_subsurfaces"
    return "$result"
}

case_client_reconnect() {
    start_client reconnect-first "$SIMPLE_SHM_BIN"
    pid="$LAST_CLIENT_PID"
    if ! wait_client_alive "$pid" 2 reconnect-first; then
        stop_client "$pid"
        return 1
    fi
    kill -9 "$pid" 2>/dev/null || true
    wait_pid_exit "$pid" 5 || true
    sleep 1

    if ! kill -0 "$WESTON_PID" 2>/dev/null; then
        say "compositor died after a client was killed"
        return 1
    fi

    start_client reconnect-second "$SIMPLE_SHM_BIN"
    pid="$LAST_CLIENT_PID"
    if wait_client_alive "$pid" 2 reconnect-second; then
        stop_client "$pid"
        return 0
    fi
    stop_client "$pid"
    return 1
}

case_drm_device() {
    if [ ! -e /dev/dri/card0 ]; then
        say "/dev/dri/card0 not found"
        return 1
    fi
    say "DRM device present: /dev/dri/card0"
    if grep -qi "drm" "$WESTON_LOG"; then
        say "weston log records DRM backend activity"
    else
        say "warning: weston log did not mention DRM"
    fi
    return 0
}

case_input_devices() {
    set -- /dev/input/event*
    if [ ! -e "$1" ]; then
        say "no /dev/input/event* devices found"
        return 1
    fi
    count=0
    for _ in "$@"; do
        count=$((count + 1))
    done
    say "input devices present: $count evdev node(s)"
    if grep -qi "libinput" "$WESTON_LOG"; then
        say "weston log records libinput activity"
    fi
    return 0
}

case_clean_shutdown() {
    pid="$WESTON_PID"
    if [ -z "$pid" ]; then
        say "compositor is not running"
        return 1
    fi
    sock="$RUNTIME_DIR/$WAYLAND_DISPLAY"
    kill "$pid" 2>/dev/null || return 1
    wait_pid_exit "$pid" 15
    rc=$?
    WESTON_PID=""
    if [ "$rc" -eq 124 ]; then
        say "compositor did not exit after SIGTERM"
        return 1
    fi
    waited=0
    while [ -e "$sock" ] && [ "$waited" -lt 5 ]; do
        sleep 1
        waited=$((waited + 1))
    done
    if [ -e "$sock" ]; then
        say "stale socket left after shutdown: $sock"
        return 1
    fi
    say "compositor exited cleanly"
    return 0
}

case_compositor_restart() {
    stop_compositor
    if ! start_compositor; then
        return 1
    fi
    if [ ! -S "$RUNTIME_DIR/$WAYLAND_DISPLAY" ]; then
        say "restarted compositor has no socket"
        return 1
    fi
    out="$WORKDIR/wayland-info-restart.txt"
    if ! run_wayland_info "$out"; then
        return 1
    fi
    if ! grep -q "wl_compositor" "$out"; then
        say "restarted compositor does not expose wl_compositor"
        return 1
    fi
    say "compositor restarted and accepted a client"
    return 0
}

run_case() {
    case_name="$1"
    shift
    if "$@"; then
        PASS=$((PASS + 1))
        say "CASE PASS $case_name"
    else
        FAIL=$((FAIL + 1))
        say "CASE FAIL $case_name"
    fi
}

skip_case() {
    skip_name="$1"
    reason="$2"
    SKIP=$((SKIP + 1))
    say "CASE SKIP $skip_name ($reason)"
}

# ---- Preconditions -------------------------------------------------------
if ! ensure_wayland_tools; then
    fatal "required Wayland userspace tools are unavailable"
fi

WESTON_BIN="$(command -v weston || true)"
WAYLAND_INFO_BIN="$(command -v wayland-info || true)"
SIMPLE_SHM_BIN="$(command -v weston-simple-shm || true)"
SUBSURFACE_BIN="$(command -v weston-subsurfaces || true)"
DAMAGE_BIN="$(command -v weston-simple-damage || true)"
for bin in "$WESTON_BIN" "$WAYLAND_INFO_BIN" "$SIMPLE_SHM_BIN" "$SUBSURFACE_BIN" "$DAMAGE_BIN"; do
    if [ -z "$bin" ]; then
        fatal "required Wayland binary is missing"
    fi
done

if ! choose_backend; then
    fatal "cannot select a Wayland backend"
fi

say "=== Weston version ==="
"$WESTON_BIN" --version 2>&1 | head -n 1 || true
say "=== backend=$BACKEND renderer=$RENDERER kind=$TEST_BACKEND_KIND ==="

if ! start_compositor; then
    fatal "Weston failed to start"
fi

# ---- Scenarios -----------------------------------------------------------
run_case compositor_socket case_compositor_socket
run_case compositor_globals case_compositor_globals
run_case shm_client case_shm_client
run_case subsurface_client case_subsurface_client
run_case damage_client case_damage_client
run_case multiple_clients case_multiple_clients
run_case client_reconnect case_client_reconnect

if [ "$TEST_BACKEND_KIND" = "drm" ]; then
    run_case drm_device case_drm_device
    run_case input_devices case_input_devices
else
    skip_case drm_device "host headless backend"
    skip_case input_devices "host headless backend"
fi

run_case clean_shutdown case_clean_shutdown
run_case compositor_restart case_compositor_restart

say "SUMMARY: PASS=$PASS FAIL=$FAIL SKIP=$SKIP"
if [ "$FAIL" -ne 0 ]; then
    say "=== weston log tail ==="
    tail -n 80 "$WESTON_LOG" 2>/dev/null || true
    say "WAYLAND_TEST_RESULT FAILED"
    say "WAYLAND_TEST_FAILED"
    TEST_DONE=1
    exit 1
fi

say "WAYLAND_TEST_RESULT PASSED"
say "WAYLAND_TEST_PASSED"
TEST_DONE=1
exit 0
