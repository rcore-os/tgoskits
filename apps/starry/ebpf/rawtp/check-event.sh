#!/bin/sh
set -eu

finish() {
    status=$?
    if [ -n "$probe_pid" ]; then
        kill -KILL "$probe_pid" 2>/dev/null || :
        wait "$probe_pid" 2>/dev/null || :
    fi
    if [ "$status" -ne 0 ] && [ -f "$log" ]; then
        cat "$log"
    fi
    rm -f "$log"
    if [ "$status" -ne 0 ]; then
        printf 'RAWTP_EVENT_FAILED %s\n' "$reason"
    else
        printf 'RAWTP_EVENT_OK parent_tid=%s\n' "$addr"
    fi
}

wait_for() {
    reason="timeout waiting for $1"
    for attempt in 1 2 3 4 5; do
        kill -0 "$probe_pid" 2>/dev/null || { reason="probe exited before $1"; exit 1; }
        if grep -Ex "$2" "$log"; then
            return
        fi
        sleep 1
    done
    exit 1
}

probe_pid=
log=
reason='cannot create probe log'
trap finish EXIT
trap 'exit 1' HUP INT TERM
log=$(mktemp)
/usr/bin/rawtp >>"$log" 2>&1 &
probe_pid=$!
wait_for attachment 'Waiting for Ctrl-C\.\.\.'

# Ignore any clone events logged before this trigger.
: >"$log"
reason='clone trigger failed'
trigger=$(timeout -s KILL 5 /usr/bin/rawtp-clone-trigger)
printf '%s\n' "$trigger"
reason='missing parent_tid address'
addr=$(printf '%s\n' "$trigger" | sed -n 's/^rawtp-trigger: .* parent_tid=\([1-9][0-9]*\)$/\1/p')
[ -n "$addr" ] || exit 1
wait_for sys_clone "\[INFO[[:blank:]]+rawtp\] sys_clone called with flags: 1100000, stack: 0x0, parent_tid: $addr"
