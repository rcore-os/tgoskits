#!/bin/sh

# This file is sourced by Alpine's login profile on every Starry boot. The
# app runner writes its current phase plus the current boot id to persistent
# ext4 before doing work, so a kernel reset can be distinguished from the
# initial ready state and from login shells spawned within the same boot (for
# example, a shell snapshot captured by `sh -l -c`).

state_file="${SELFHOST_STATE_FILE:-/opt/starry-selfhost.state}"
boot_id_file="${SELFHOST_BOOT_ID_FILE:-/proc/sys/kernel/random/boot_id}"

if [ -r "$state_file" ]; then
    state=""
    run_id=""
    phase="unknown"
    state_boot_id=""
    IFS=' ' read -r state run_id phase state_boot_id <"$state_file"

    if [ "$state" = "running" ]; then
        current_boot_id="$(cat "$boot_id_file" 2>/dev/null || true)"
        if [ -z "$state_boot_id" ] \
            || [ -z "$current_boot_id" ] \
            || [ "$state_boot_id" != "$current_boot_id" ]; then
            echo "SELF_COMPILE_FAILED: unexpected guest reboot during $phase (run_id=$run_id)"
            sync 2>/dev/null || true

            poweroff -f 2>/dev/null || poweroff 2>/dev/null || true
            return 1 2>/dev/null || exit 1
        fi
    fi
fi

unset state_file boot_id_file state run_id phase state_boot_id current_boot_id
true
