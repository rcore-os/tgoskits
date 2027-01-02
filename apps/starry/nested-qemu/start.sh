#!/bin/sh
set -eu
cd "$(dirname "$0")"
if [ "${1:-}" = compare ]; then
    for mode in tcg kvm; do
        echo "NESTED_PAIR_START accel=$mode"
        read -r begin _ < /proc/uptime
        sh ./boot.sh "$mode"
        read -r end _ < /proc/uptime
        awk -v mode="$mode" -v start="$begin" -v end="$end" \
            'BEGIN {printf "NESTED_TIME accel=%s seconds=%.2f\n", mode, end-start}'
    done
    echo "NESTED_PAIR_PASSED boot=$(cat boot-id)"
    exit
fi
echo "NESTED_OUTER $(uname -m)"
if test -f ./codex.sh; then
    env -i PATH=/usr/bin:/bin SHELL=/bin/sh TERM=xterm-256color sh ./codex.sh
    echo NESTED_BOOT_PASSED
else
    sh ./boot.sh
    printf 'NESTED_BOOT_PASSED arch=%s boot=%s\n' "$(cat inner-arch)" "$(cat boot-id)"
fi
