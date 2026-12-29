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
command -v mawk >/dev/null 2>&1 || fail mawk-missing

work_dir=$(mktemp -d /tmp/ballpick-ivshmem.XXXXXX) || fail log
trap 'rm -rf -- "$work_dir"' EXIT
printf 'Starting IVSHMEM bandwidth test. Each data size runs for 100 rounds.\n'

# The benchmark line-buffers stdout. Read the pipe one line at a time and
# preserve the benchmark exit status separately from the result check.
output_status=0
(
    status=0
    "$benchmark" 2>&1 || status=$?
    printf '%s\n' "$status" > "$work_dir/status"
) | LC_ALL=C mawk -W interactive -v summary="$work_dir/summary" '
    BEGIN {
        sizes[1] = 262144; labels[1] = "256 KiB"
        sizes[2] = 524288; labels[2] = "512 KiB"
        sizes[3] = 1048576; labels[3] = "1 MiB"
        sizes[4] = 10485760; labels[4] = "10 MiB"
        mb_per_mib = 1048576 / 1000000
        gbps_per_mib = 8 * 1048576 / 1000000000
        threshold = 1
    }
    function check_rate(rate, direction) {
        if (lowest_case == "" || rate < lowest) {
            lowest = rate
            lowest_case = labels[count]
            lowest_direction = direction
        }
        if (rate < threshold) {
            printf "FAIL: %s %s %.6f Gbps is below %.3f Gbps.\n",
                labels[count], direction, rate, threshold
            failed = 1
        }
    }
    /^\[test_output\] average sendBandwidth = / {
        if (++count > 4 || $17 != sizes[count] || $14 != "100," ||
            $5 !~ /^[0-9]+\.[0-9]+$/ || $10 !~ /^[0-9]+\.[0-9]+$/) {
            failed = 1
            print
            fflush()
            next
        }
        write_gbps = $5 * gbps_per_mib
        read_gbps = $10 * gbps_per_mib
        printf "%s complete: average write %.3f Gbps (%.2f MB/s), average read %.3f Gbps (%.2f MB/s).\n",
            labels[count], write_gbps, $5 * mb_per_mib, read_gbps, $10 * mb_per_mib
        check_rate(write_gbps, "write")
        check_rate(read_gbps, "read")
        fflush()
        next
    }
    /^AXVISOR_IVSHMEM_BENCH_RESULT=PASS .* verified_chunks=400$/ {
        verified = 1
    }
    { print; fflush() }
    END {
        if (count != 4 || failed || !verified)
            exit 1
        printf "PASS: Verified 400 of 400 blocks. Lowest: %.3f Gbps (%s %s). Required: %.3f Gbps.\n",
            lowest, lowest_case, lowest_direction, threshold > summary
    }
' || output_status=$?

read -r status < "$work_dir/status" || fail benchmark-status
[ "$status" -eq 0 ] || fail "benchmark-exit-$status"
[ "$output_status" -eq 0 ] || fail bandwidth
cat "$work_dir/summary"
printf 'BALLPICK_IVSHMEM_BANDWIDTH=PASS min_gbps=1\n'
