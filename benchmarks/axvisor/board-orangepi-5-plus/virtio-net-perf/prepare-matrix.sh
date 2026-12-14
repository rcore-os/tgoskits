#!/usr/bin/env bash

set -euo pipefail

CASE_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd -P)
WORKSPACE_ROOT=$(cd -- "${CASE_DIR}/../../../.." >/dev/null 2>&1 && pwd -P)
TARGET_DIR="${AXBUILD_TARGET_DIR:-${WORKSPACE_ROOT}/target}"
if [[ "$TARGET_DIR" != /* ]]; then
    TARGET_DIR="${WORKSPACE_ROOT}/${TARGET_DIR}"
fi

LINUX_PREPARE="${CASE_DIR}/prepare-linux-guest.sh"
STARRY_BUILD_CONFIG="${CASE_DIR}/performance/guest-build-starry.toml"
LINUX_OUTPUT_DIR="${TARGET_DIR}/axbuild/virtio-net-perf/linux"
STARRY_OUTPUT_DIR="${TARGET_DIR}/axbuild/virtio-net-perf/starry"
STARRY_KERNEL="${TARGET_DIR}/aarch64-unknown-none-softfloat/release/starryos.bin"

WORK_DIR=""

cleanup() {
    [[ -z "$WORK_DIR" ]] || rm -rf "$WORK_DIR"
}
trap cleanup EXIT

usage() {
    cat <<'EOF'
Prepare the Linux and StarryOS guests for the virtio-net benchmark.

Usage:
  prepare-matrix.sh

The existing prepare-linux-guest.sh script is the source of the BusyBox
initramfs base, pinned iperf3 3.19.1, and shared guest helper. This script
unpacks both validated Linux images, replaces their /init files, and repacks
role-specific StarryOS images.

Optional environment:
  AXBUILD_TARGET_DIR  Cargo target directory supplied by host_prepare.
  BASE_INITRAMFS      Forwarded to prepare-linux-guest.sh.
  IPERF3_BIN          Forwarded to prepare-linux-guest.sh.
  IPERF3_BUILD_JOBS   Forwarded to prepare-linux-guest.sh.
EOF
}

die() {
    printf '[virtio-net-starry] error: %s\n' "$*" >&2
    exit 1
}

require_command() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

prepare_linux_guests() {
    printf '[virtio-net-starry] preparing Linux guests\n'
    (
        export AXBUILD_TARGET_DIR="$TARGET_DIR"
        export CARGO_TARGET_DIR="$TARGET_DIR"
        bash "$LINUX_PREPARE" prepare
    )
    [[ -s "${LINUX_OUTPUT_DIR}/initramfs-vm1.cpio.gz" ]] ||
        die "Linux server initramfs was not created"
    [[ -s "${LINUX_OUTPUT_DIR}/initramfs-vm2.cpio.gz" ]] ||
        die "Linux client initramfs was not created"
}

prepare_starry_kernel() {
    local cargo_bin="${CARGO:-cargo}"

    require_command "$cargo_bin"
    [[ -f "$STARRY_BUILD_CONFIG" ]] ||
        die "StarryOS build config is missing: ${STARRY_BUILD_CONFIG}"
    printf '[virtio-net-starry] building StarryOS guest kernel\n'
    (
        export CARGO_TARGET_DIR="$TARGET_DIR"
        cd "$WORKSPACE_ROOT"
        "$cargo_bin" xtask starry build \
            --config "$STARRY_BUILD_CONFIG" \
            --smp 1
    )
    [[ -s "$STARRY_KERNEL" ]] ||
        die "StarryOS kernel binary was not created: ${STARRY_KERNEL}"
}

unpack_linux_guest() {
    local source="$1"
    local rootfs="$2"

    install -d "$rootfs"
    gzip -dc "$source" | (
        cd "$rootfs"
        cpio -idmu --no-absolute-filenames
    )
    [[ -x "${rootfs}/bin/busybox" ]] ||
        die "Linux initramfs has no executable /bin/busybox"
    [[ -x "${rootfs}/usr/bin/iperf3" ]] ||
        die "Linux initramfs has no executable /usr/bin/iperf3"
    [[ -x "${rootfs}/usr/local/bin/axvisor-virtio-net-bench" ]] ||
        die "Linux initramfs has no shared guest benchmark helper"
}

write_init() {
    local rootfs="$1"
    local role="$2"
    local guest_ip="$3"

    {
        printf '%s\n' '#!/bin/sh' 'set +e'
        printf "role='%s'\n" "$role"
        printf "guest_ip='%s'\n" "$guest_ip"
        cat <<'EOF'

export PATH=/bin:/sbin:/usr/bin:/usr/sbin:/usr/local/bin:/usr/local/sbin

setup_fail() {
    echo "AXVISOR_VIRTIO_NET_BENCH_SETUP_FAIL role=${role} ip=${guest_ip} reason=$1"
    exec /bin/sh -i
}

if [ ! -x /bin/busybox ]; then
    echo "AXVISOR_VIRTIO_NET_BENCH_SETUP_FAIL role=${role} ip=${guest_ip} reason=busybox_missing"
    exit 1
fi

/bin/busybox --install -s >/dev/null 2>&1 || setup_fail busybox_install

if [ ! -c /dev/urandom ]; then
    setup_fail dev_urandom_missing
fi
if [ ! -x /usr/bin/iperf3 ]; then
    setup_fail iperf3_missing
fi
if [ ! -x /usr/local/bin/axvisor-virtio-net-bench ]; then
    setup_fail guest_helper_missing
fi

attempt=0
while ! /bin/busybox ip link show eth0 >/dev/null 2>&1; do
    if [ "$attempt" -ge 30 ]; then
        setup_fail eth0_missing
    fi
    attempt=$((attempt + 1))
    /bin/busybox sleep 1
done

/bin/busybox ifconfig eth0 "${guest_ip}" netmask 255.255.255.0 up ||
    setup_fail eth0_address

ifconfig_output=$(/bin/busybox ifconfig eth0 2>&1 || true)
printf '%s\n' "$ifconfig_output"
case "$ifconfig_output" in
    *"$guest_ip"*) ;;
    *) setup_fail eth0_address_verify ;;
esac

if [ "$role" = server ]; then
    server_log=/tmp/iperf3-server.log
    /usr/bin/iperf3 -s -p 5201 --format g --forceflush >"$server_log" 2>&1 &
    server_pid=$!
    attempt=0
    while ! /bin/busybox grep -qF 'Server listening on 5201' "$server_log"; do
        if ! /bin/busybox kill -0 "$server_pid" 2>/dev/null; then
            /bin/busybox cat "$server_log"
            setup_fail iperf3_server_exited
        fi
        if [ "$attempt" -ge 20 ]; then
            /bin/busybox cat "$server_log"
            setup_fail iperf3_server_not_listening
        fi
        attempt=$((attempt + 1))
        /bin/busybox sleep 1
    done
    if ! /bin/busybox kill -0 "$server_pid" 2>/dev/null; then
        /bin/busybox cat "$server_log"
        setup_fail iperf3_server_exited
    fi
    /bin/busybox cat "$server_log"
fi

echo "AXVISOR_VIRTIO_NET_BENCH_READY role=${role} ip=${guest_ip}"
exec /bin/sh -i
EOF
    } >"${rootfs}/init"
    chmod 0755 "${rootfs}/init"
}

pack_image() {
    local rootfs="$1"
    local output="$2"

    (
        cd "$rootfs"
        find . -print0 |
            LC_ALL=C sort -z |
            cpio --null -H newc --owner=0:0 -o 2>/dev/null |
            gzip -9 -n
    ) >"$output"
    [[ -s "$output" ]] || die "failed to create StarryOS initramfs: ${output}"
}

prepare_starry_image() {
    local role="$1"
    local guest_ip="$2"
    local source="$3"
    local output="$4"
    local rootfs="${WORK_DIR}/${role}"
    local staged="${WORK_DIR}/${role}.cpio.gz"

    printf '[virtio-net-starry] creating StarryOS %s initramfs\n' "$role"
    unpack_linux_guest "$source" "$rootfs"
    write_init "$rootfs" "$role" "$guest_ip"
    pack_image "$rootfs" "$staged"
    mv -f "$staged" "$output"
}

prepare() {
    require_command cpio
    require_command gzip
    require_command mktemp
    require_command sort

    install -d "$LINUX_OUTPUT_DIR" "$STARRY_OUTPUT_DIR"
    WORK_DIR=$(mktemp -d "${STARRY_OUTPUT_DIR}/prepare.XXXXXX")

    prepare_linux_guests
    prepare_starry_kernel
    prepare_starry_image \
        server \
        "10.0.2.15" \
        "${LINUX_OUTPUT_DIR}/initramfs-vm1.cpio.gz" \
        "${STARRY_OUTPUT_DIR}/initramfs-server.cpio.gz"
    prepare_starry_image \
        client \
        "10.0.2.16" \
        "${LINUX_OUTPUT_DIR}/initramfs-vm2.cpio.gz" \
        "${STARRY_OUTPUT_DIR}/initramfs-client.cpio.gz"

    printf '[virtio-net-starry] %s\n' "$STARRY_KERNEL"
    printf '[virtio-net-starry] %s\n' \
        "${STARRY_OUTPUT_DIR}/initramfs-server.cpio.gz"
    printf '[virtio-net-starry] %s\n' \
        "${STARRY_OUTPUT_DIR}/initramfs-client.cpio.gz"
}

case "${1:-prepare}" in
    prepare)
        prepare
        ;;
    -h | --help | help)
        usage
        ;;
    *)
        usage >&2
        die "unsupported command: $1"
        ;;
esac
