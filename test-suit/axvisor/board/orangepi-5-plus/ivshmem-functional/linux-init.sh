#!/bin/sh

export PATH=/bin:/sbin:/usr/bin:/usr/sbin
export ENV=/etc/profile

interactive_shell() {
    export HOME=/root
    export LOGNAME=root
    export USER=root
    export HOSTNAME=linux-ivshmem
    export PS1='root@linux-ivshmem:~# '
    export ENV=/etc/profile
    exec /bin/busybox sh -i
}

fail() {
    echo "BALLPICK_LINUX_INIT_FAIL stage=linux-init reason=$*"
    interactive_shell
    while :; do
        /bin/busybox usleep 1000000 2>/dev/null || :
    done
}

[ -x /bin/busybox ] || {
    echo "BALLPICK_LINUX_INIT_FAIL stage=linux-init reason=busybox"
    while :; do :; done
}

if ! /bin/busybox grep -Eq '^[^[:space:]]+ /proc proc ' /proc/mounts 2>/dev/null; then
    /bin/busybox mount -t proc proc /proc || fail proc
fi
if ! /bin/busybox grep -Eq '^[^[:space:]]+ /sys sysfs ' /proc/mounts 2>/dev/null; then
    /bin/busybox mount -t sysfs sysfs /sys || fail sysfs
fi
if ! /bin/busybox grep -Eq '^[^[:space:]]+ /dev devtmpfs ' /proc/mounts; then
    /bin/busybox mount -t devtmpfs devtmpfs /dev || fail devtmpfs
fi

[ -x /usr/bin/ivshmem-roundtrip ] ||
    fail "missing /usr/bin/ivshmem-roundtrip"
[ -r /lib/modules/ivshmem.ko ] ||
    fail "missing /lib/modules/ivshmem.ko"
[ -r /etc/ivshmem-release ] ||
    fail "missing /etc/ivshmem-release"

expected_release=$(/bin/busybox cat /etc/ivshmem-release)
actual_release=$(/bin/busybox uname -r)
[ "$actual_release" = "$expected_release" ] ||
    fail "kernel mismatch image=$actual_release kdir=$expected_release"

/bin/busybox insmod /lib/modules/ivshmem.ko ||
    fail "cannot load /lib/modules/ivshmem.ko"
[ -d /sys/module/ivshmem ] ||
    fail "ivshmem module did not create sysfs state"

device_found=0
for device in /dev/tgos-ivshmem-*; do
    if [ -c "$device" ]; then
        device_found=1
        echo "ivshmem device=$device"
    fi
done
[ "$device_found" -eq 1 ] ||
    fail "ivshmem module did not create a character device"

echo "BALLPICK_LINUX_READY release=$actual_release"
interactive_shell
