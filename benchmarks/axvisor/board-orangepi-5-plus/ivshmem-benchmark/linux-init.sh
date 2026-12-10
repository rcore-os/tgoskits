#!/bin/busybox sh
# SPDX-License-Identifier: Apache-2.0

idle() {
    while :; do
        /bin/busybox sleep 3600
    done
}

fail() {
    printf 'IVSHMEM_LINUX_INIT FAIL reason=%s\n' "$1"
    idle
}

module=/lib/modules/ivshmem.ko
benchmark=/usr/bin/ivshmem-linux-bench
release_file=/etc/ivshmem-linux-release

/bin/busybox mount -t proc proc /proc || fail proc
/bin/busybox mount -t sysfs sysfs /sys || fail sysfs
if ! /bin/busybox grep -Eq '^[^[:space:]]+ /dev devtmpfs ' /proc/mounts; then
    /bin/busybox mount -t devtmpfs devtmpfs /dev || fail devtmpfs
fi

[ -r "$module" ] || fail module-missing
[ -x "$benchmark" ] || fail program-missing
actual_release=$(/bin/busybox uname -r) || fail uname
expected_release=$(/bin/busybox cat "$release_file") || fail release-missing
if [ -z "$expected_release" ] || [ "$actual_release" != "$expected_release" ]; then
    printf 'ivshmem kernel release mismatch image=%s kdir=%s\n' "$actual_release" "$expected_release"
    fail release-mismatch
fi
/bin/busybox insmod "$module" || fail insmod
set -- /dev/tgos-ivshmem-*
[ -c "$1" ] || fail device-missing
printf 'ivshmem.ko loaded release=%s\n' "$actual_release"

"$benchmark" || fail benchmark-exit
printf 'IVSHMEM_LINUX_INIT BENCHMARK_EXIT=0 stable=idle\n'
idle
