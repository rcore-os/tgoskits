#!/usr/bin/env bash
set -euo pipefail
# init=/bin/sh does not guarantee that procfs and sysfs are mounted.
mounted_proc=0
mounted_sys=0
cleanup() {
    if (( mounted_sys )); then umount /sys; fi
    if (( mounted_proc )); then umount /proc; fi
}
trap cleanup EXIT
if ! mountpoint -q /proc; then
    mount -t proc proc /proc
    mounted_proc=1
fi
if ! mountpoint -q /sys; then
    mount -t sysfs sysfs /sys
    mounted_sys=1
fi
if ! compgen -G '/proc/device-tree/cpus/cpu@*' >/dev/null ||
    [[ $(</sys/devices/system/cpu/online) != 0-7 ]]; then
    echo 'ISOLATION_FAIL: expected the CPU device tree and eight online CPUs' >&2
    exit 1
fi

fail=0
for cpu in /proc/device-tree/cpus/cpu@*; do
    [[ -d $cpu ]] || continue
    for prop in operating-points-v2 operating-points clocks cpu-supply mem-supply \
        clock-names nvmem-cells nvmem-cell-names dynamic-power-coefficient \
        cpu-idle-states next-level-cache; do
        if [[ -e $cpu/$prop ]]; then
            printf 'UNEXPECTED physical CPU power binding: %s/%s\n' "$cpu" "$prop" >&2
            fail=1
        fi
    done
done
if [[ -d /sys/devices/system/cpu/cpufreq ]] && [[ -n "$(ls -A /sys/devices/system/cpu/cpufreq 2>/dev/null)" ]]; then
    printf 'UNEXPECTED guest CPUFreq policy present\n' >&2
    fail=1
fi
for cpu_cpufreq in /sys/devices/system/cpu/cpu*/cpufreq; do
    if [[ -e $cpu_cpufreq ]]; then
        printf 'UNEXPECTED guest CPUFreq control link: %s\n' "$cpu_cpufreq" >&2
        fail=1
    fi
done
# Host-owned RK3588 power providers stay descriptive in the guest tree; their
# MMIO/IRQ access properties must not be exposed to a non-authorized guest.
for node in /spi@feb20000 /i2c@fd880000 /syscon@fd590000 \
    /syscon@fd592000 /syscon@fd594000 /syscon@fd598000 \
    /spi@feb20000/rk806single@0/regulators/PLDO_REG5; do
    [[ -d /proc/device-tree$node ]] || continue
    for prop in reg ranges interrupts interrupts-extended clocks; do
        if [[ -e /proc/device-tree$node/$prop ]]; then
            printf 'UNEXPECTED host power provider access property: %s/%s\n' \
                "$node" "$prop" >&2
            fail=1
        fi
    done
done
# This host-fixed guest disables the SD slot and boots from eMMC, so it must
# not acquire any mediated vqmmc regulator/GPIO projection.
for mediated in /proc/device-tree/host-mediated-*; do
    if [[ -e $mediated ]]; then
        printf 'UNEXPECTED mediated voltage node: %s\n' "$mediated" >&2
        fail=1
    fi
done
if [[ -d /sys/class/regulator ]]; then
    if grep -qx 'vccio_sd_s0' /sys/class/regulator/regulator.*/name 2>/dev/null; then
        printf 'UNEXPECTED guest vccio_sd_s0 regulator\n' >&2
        fail=1
    fi
fi
if (( fail )); then
    printf 'ISOLATION_FAIL\n' >&2
    exit 1
fi
printf 'ISOLATION_PASS: guest CPU nodes expose no physical power bindings and no guest CPUFreq policy\n'
