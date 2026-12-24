#!/bin/sh
set -eu

finish() {
    status=$?
    if [ -n "$probe_pid" ]; then
        kill -KILL "$probe_pid" 2>/dev/null || :
        wait "$probe_pid" 2>/dev/null || :
    fi
    if [ -n "$dir" ]; then
        if [ "$status" -ne 0 ] && [ -f "$dir/log" ]; then
            cat "$dir/log"
        fi
        rm -f "$dir/log" "$dir/input"
        rmdir "$dir"
    fi
    if [ "$status" -ne 0 ]; then
        printf 'MYTRACE_EVENT_FAILED %s\n' "$reason"
    else
        printf 'MYTRACE_EVENT_OK filename=%s\n' "$path"
    fi
}

wait_for() {
    reason="timeout waiting for $1"
    for attempt in 1 2 3 4 5; do
        kill -0 "$probe_pid" 2>/dev/null || { reason="probe exited before $1"; exit 1; }
        if grep -Ex "$2" "$dir/log"; then
            return
        fi
        sleep 1
    done
    exit 1
}

probe_pid=
dir=
reason='cannot prepare test file'
trap finish EXIT
trap 'exit 1' HUP INT TERM
dir=$(mktemp -d /tmp/mytrace-XXXXXX)
path="$dir/input"
: >"$path"
/usr/bin/mytrace >"$dir/log" 2>&1 &
probe_pid=$!
wait_for attachment 'Waiting for Ctrl-C\.\.\.'

reason='cannot open test file'
timeout -s KILL 5 /bin/busybox cat "$path" >/dev/null
wait_for sys_enter_openat "\[INFO[[:blank:]]+mytrace\] Kernel tracepoint sys_enter_openat called, filename :$path"
