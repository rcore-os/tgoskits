#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
set -eu

export PATH=/usr/sbin:/usr/bin:/sbin:/bin
case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
module=$case_dir/ivshmem.ko
benchmark=$case_dir/ivshmem-linux-bench

fail() {
    printf 'BALLPICK_IVSHMEM_FAIL reason=%s\n' "$1" >&2
    exit 1
}

[ -r /proc/self/mountinfo ] || mount -t proc proc /proc || fail proc
[ -r /sys/class/block/vda/dev ] || mount -t sysfs sysfs /sys || fail sysfs
vda=$(cat /sys/class/block/vda/dev) || fail vda
awk -v device="$vda" '
    $3 == device && $5 == "/" && $6 ~ /(^|,)ro(,|$)/ {
        for (i = 7; i < NF; i++)
            if ($i == "-" && $(i + 1) == "ext4")
                found = 1
    }
    END { exit !found }
' /proc/self/mountinfo || fail root-mount
printf 'BALLPICK_IVSHMEM_ROOT=/dev/vda fstype=ext4 ro\n'

if ! awk '$2 == "/tmp" && $3 == "tmpfs" { found = 1 } END { exit !found }' /proc/mounts; then
    mount -t tmpfs -o mode=1777 tmpfs /tmp || fail tmpfs
fi

expected=$(modinfo -F vermagic "$module") || fail module-release
[ "${expected%% *}" = "$(uname -r)" ] || fail kernel-release
if [ ! -d /sys/module/ivshmem ]; then
    insmod "$module" || fail insmod
fi
set -- /dev/tgos-ivshmem-*
[ -c "$1" ] || fail device-missing

log=$(mktemp /tmp/ballpick-ivshmem.XXXXXX) || fail log
trap 'rm -f -- "$log"' EXIT
printf 'Starting IVSHMEM roundtrip benchmark\n'
status=0
"$benchmark" > "$log" 2>&1 || status=$?
cat "$log"
[ "$status" -eq 0 ] || fail "benchmark-exit-$status"

# The benchmark logs MB/s but calculates MiB/s.
awk '
    BEGIN {
        sizes[1] = 262144; sizes[2] = 524288
        sizes[3] = 1048576; sizes[4] = 10485760
        minimum = 1000000000 / (8 * 1024 * 1024)
    }
    /^\[test_output\] average sendBandwidth = / {
        if (++count > 4 || $17 != sizes[count] || $14 != "100," ||
            $5 !~ /^[0-9]+\.[0-9]+$/ || $10 !~ /^[0-9]+\.[0-9]+$/ ||
            $5 < minimum || $10 < minimum)
            failed = 1
    }
    END { exit (count != 4 || failed) }
' "$log" || fail bandwidth
printf 'BALLPICK_IVSHMEM_BANDWIDTH=PASS min_gbps=1\n'
