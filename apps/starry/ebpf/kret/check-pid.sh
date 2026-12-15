#!/bin/sh
set -eu

log=$(mktemp)
/usr/bin/kret >"$log" 2>&1 &
probe_pid=$!
trap 'kill "$probe_pid" 2>/dev/null || :; wait "$probe_pid" 2>/dev/null || :; rm -f "$log"' EXIT

fail() {
    cat "$log"
    printf 'KRET_PID_FAILED %s\n' "$1"
    exit 1
}

for attempt in 1 2 3 4 5; do
    if grep -Fxq 'Waiting for Ctrl-C...' "$log"; then
        break
    fi
    kill -0 "$probe_pid" 2>/dev/null || fail 'probe exited before attaching'
    sleep 1
done
grep -Fxq 'Waiting for Ctrl-C...' "$log" || fail 'probe did not attach'

trigger_pid=$(sh -c 'echo "$$"')
printf 'kret-trigger-pid=%s\n' "$trigger_pid"
for attempt in 1 2 3 4 5; do
    if grep -F "Function (sys_getpid) returned: a0=$trigger_pid," "$log"; then
        printf 'KRET_PID_OK pid=%s\n' "$trigger_pid"
        exit 0
    fi
    kill -0 "$probe_pid" 2>/dev/null || fail 'probe exited before returning a PID'
    sleep 1
done
fail "probe did not return PID $trigger_pid"
