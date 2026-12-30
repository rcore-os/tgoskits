#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu
case_dir=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
cd "$case_dir/../../../../.."
: "${TGOS_PREBUILT_ASSETS_DIR:?Point to a verified local Alpine image set for the offline guest}"
if [ "$#" -eq 0 ]; then
    set -- msix shared intx
fi
for mode in "$@"; do
    unshare --user --map-root-user --net --fork --kill-child=TERM sh -ec '
        # The outer benchmark is recorded on the host, whose loopback
        # service cannot run QEMU against a TAP in this network namespace.
        # Keep a separate foreground service for each nested xtask.
        unset OSTOOL_SERVICE_DIR
        if [ -n "${TG_EXECUTION_DIR:-}" ]; then
            export TG_EXECUTION_DIR="$TG_EXECUTION_DIR/mq-$1"
            mkdir -p "$TG_EXECUTION_DIR"
            export OSTOOL_SERVICE_DIR="$TG_EXECUTION_DIR/service"
        fi
        ip link set lo up
        ip tuntap add dev mqtap mode tap multi_queue
        ip addr add 10.0.2.2/24 dev mqtap
        ip link set mqtap up
        ip -6 addr add fd73:6773::2/64 dev mqtap nodad
        exec python3 "$0/verify.py" "$@"
    ' "$case_dir" "$mode"
done
