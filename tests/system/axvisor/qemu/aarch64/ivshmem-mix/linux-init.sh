#!/bin/busybox sh

module_path=/lib/modules/ivshmem.ko
pairwise=/bin/ivshmem-pairwise-linux
release_path=/etc/ivshmem-linux-release

fail() {
    echo "IVSHMEM_PAIRWISE_FAIL stage=linux-init reason=$*"
    exec /bin/busybox sh -i
}

/bin/busybox mount -t proc proc /proc || fail proc
/bin/busybox mount -t sysfs sysfs /sys || fail sysfs
if ! /bin/busybox grep -Eq '^[^[:space:]]+ /dev devtmpfs ' /proc/mounts; then
    /bin/busybox mount -t devtmpfs devtmpfs /dev || fail devtmpfs
fi

[ -r "$module_path" ] || fail "missing $module_path"
[ -x "$pairwise" ] || fail "missing $pairwise"
[ -r "$release_path" ] || fail "missing $release_path"

actual_release=$(/bin/busybox uname -r)
expected_release=$(/bin/busybox cat "$release_path")
[ "$actual_release" = "$expected_release" ] ||
    fail "kernel/module pairing mismatch image=$actual_release kdir=$expected_release"

/bin/busybox insmod "$module_path" || fail "cannot load $module_path"
[ -d /sys/module/ivshmem ] || fail "ivshmem module did not create sysfs state"

echo "ivshmem.ko loaded release=$actual_release"
exec "$pairwise"
