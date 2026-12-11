#!/bin/sh
# ffplay GL-on-Wayland test — verify full Mesa/llvmpipe GL pipeline
set -eu

export PATH=/usr/bin:/bin:/sbin:/usr/sbin
export LIBSEAT_BACKEND=noop
export LIBGL_ALWAYS_SOFTWARE=1
unset DISPLAY

run_dir=$(mktemp -d /tmp/ffplay.XXXXXX)
export XDG_RUNTIME_DIR="$run_dir" WAYLAND_DISPLAY=wayland-0
weston_pid=

cleanup() {
    status=$?
    if [ -n "$weston_pid" ]; then
        kill -KILL "$weston_pid" 2>/dev/null || true
        wait "$weston_pid" 2>/dev/null || true
    fi
    if [ "$status" -ne 0 ]; then
        for log in "$run_dir"/weston.log "$run_dir"/weston-stderr.log "$run_dir"/ffplay.log; do
            if [ -s "$log" ]; then
                printf '\n--- %s ---\n' "${log##*/}"
                tail -n 30 "$log"
            fi
        done
    fi
    rm -rf "$run_dir"
    if [ "$status" -eq 0 ]; then
        echo FFPLAY_TEST_PASSED
    else
        echo FFPLAY_TEST_FAILED
    fi
    exit "$status"
}
trap cleanup EXIT

[ -e /dev/dri/card0 ] || { echo "missing /dev/dri/card0" >&2; exit 1; }
LIBGL_DEBUG=verbose weston --backend=drm-backend.so --renderer=gl --shell=kiosk-shell.so \
    --no-config --idle-time=0 --socket="$WAYLAND_DISPLAY" --log="$run_dir/weston.log" \
    >"$run_dir/weston-stderr.log" 2>&1 &
weston_pid=$!

# llvmpipe may need time to initialize under TCG; wait for the actual socket.
wayland_timeout=${WAYLAND_TIMEOUT:-300}
elapsed=0
while [ ! -S "$run_dir/$WAYLAND_DISPLAY" ]; do
    kill -0 "$weston_pid" 2>/dev/null || { echo "Weston exited before creating its socket" >&2; exit 1; }
    [ "$elapsed" -lt "$wayland_timeout" ] || { echo "Weston socket timed out" >&2; exit 1; }
    sleep 1
    elapsed=$((elapsed + 1))
done

echo "Playing /usr/share/test.mp4 on Weston/Wayland"
SDL_VIDEODRIVER=wayland LD_BIND_NOW=1 \
    timeout 60 ffplay -hide_banner -autoexit -an -vf showinfo \
        /usr/share/test.mp4 >"$run_dir/ffplay.log" 2>&1
grep -Eq 'showinfo.* n:[[:space:]]*[1-9][0-9]*[[:space:]]+pts:' "$run_dir/ffplay.log" || {
    echo "ffplay exited without decoding multiple frames" >&2
    exit 1
}
if grep -q 'failed to create kms fb:' "$run_dir/weston.log"; then
    echo "Weston could not register the scanout framebuffer" >&2
    exit 1
fi
kill -0 "$weston_pid"
echo "ffplay decoded multiple frames and reached EOF"
