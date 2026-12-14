#!/usr/bin/env bash

set -euo pipefail

CASE_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd -P)
WORKSPACE_ROOT=$(cd -- "${CASE_DIR}/../../../.." >/dev/null 2>&1 && pwd -P)
TARGET_DIR="${AXBUILD_TARGET_DIR:-${WORKSPACE_ROOT}/target}"
if [[ "$TARGET_DIR" != /* ]]; then
    TARGET_DIR="${WORKSPACE_ROOT}/${TARGET_DIR}"
fi

OUTPUT_DIR="${TARGET_DIR}/axbuild/virtio-net-perf/linux"
CACHE_DIR="${TARGET_DIR}/axbuild/virtio-net-perf/cache"
GUEST_BENCH="${CASE_DIR}/performance/guest-iperf3.sh"
BASE_IMAGE_NAME="initramfs-aarch64-busybox.cpio.gz"
BASE_INITRAMFS="${BASE_INITRAMFS:-}"
IPERF3_BIN="${IPERF3_BIN:-}"
IPERF3_VERSION="3.19.1"
IPERF3_URL="https://downloads.es.net/pub/iperf/iperf-${IPERF3_VERSION}.tar.gz"
IPERF3_SHA256="dc63f89ec581ea99f8b558d8eb35109de06383010db5a1906c208a562ba0c270"
IPERF3_CACHE="${CACHE_DIR}/iperf3-${IPERF3_VERSION}-aarch64-static"
SOURCE_ARCHIVE="${CACHE_DIR}/iperf-${IPERF3_VERSION}.tar.gz"
IPERF3_PATH=""

WORK_DIR=""
TMP_VM1=""
TMP_VM2=""

cleanup() {
    [[ -z "$WORK_DIR" ]] || rm -rf "$WORK_DIR"
    [[ -z "$TMP_VM1" ]] || rm -f "$TMP_VM1"
    [[ -z "$TMP_VM2" ]] || rm -f "$TMP_VM2"
}
trap cleanup EXIT

usage() {
    cat <<'EOF'
Prepare the two Linux initramfs images for the virtio-net iperf3 benchmark.

Usage:
  prepare-linux-guest.sh prepare

The script finds the managed official initramfs-aarch64-busybox.cpio.gz below
the axbuild rootfs cache, pulling it with `cargo xtask image pull` when absent.
It builds and caches a static AArch64 iperf3 3.19.1 from the pinned source.

Optional environment:
  AXBUILD_TARGET_DIR  Cargo target directory supplied by host_prepare.
  BASE_INITRAMFS      Existing official BusyBox initramfs to reuse.
  IPERF3_BIN          Existing static AArch64 iperf3 executable to reuse.
  IPERF3_BUILD_JOBS   Parallel make jobs for the default iperf3 build.
EOF
}

die() {
    printf '[virtio-net-image] error: %s\n' "$*" >&2
    exit 1
}

require_command() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

download_file() {
    local url="$1"
    local output="$2"

    if command -v curl >/dev/null 2>&1; then
        curl -fL --retry 3 --retry-delay 1 -o "$output" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -O "$output" "$url"
    else
        die "curl or wget is required to download ${url}"
    fi
}

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual

    actual=$(sha256sum "$path" | awk '{print $1}')
    [[ "$actual" == "$expected" ]] || {
        die "SHA-256 mismatch for ${path}: expected ${expected}, got ${actual}"
    }
}

is_static_aarch64() {
    local path="$1"
    local header
    local dynamic

    [[ -f "$path" && -s "$path" && -x "$path" ]] || return 1
    header=$(readelf -h "$path" 2>/dev/null || true)
    [[ "$header" == *AArch64* ]] || return 1
    dynamic=$(readelf -d "$path" 2>/dev/null || true)
    [[ "$dynamic" == *"There is no dynamic section in this file"* ]] || return 1
}

find_managed_initramfs() {
    local rootfs_dir="${TARGET_DIR}/axbuild/rootfs"

    [[ -d "$rootfs_dir" ]] || return 0
    find "$rootfs_dir" -type f -name "$BASE_IMAGE_NAME" -print -quit 2>/dev/null || true
}

ensure_base_initramfs() {
    local cargo_bin="${CARGO:-cargo}"

    if [[ -n "$BASE_INITRAMFS" ]]; then
        [[ -f "$BASE_INITRAMFS" ]] || die "BASE_INITRAMFS does not exist: ${BASE_INITRAMFS}"
        return
    fi

    BASE_INITRAMFS=$(find_managed_initramfs)
    if [[ -z "$BASE_INITRAMFS" && "$TARGET_DIR" != "${WORKSPACE_ROOT}/target" ]]; then
        BASE_INITRAMFS=$(
            find "${WORKSPACE_ROOT}/target/axbuild/rootfs" \
                -type f -name "$BASE_IMAGE_NAME" -print -quit 2>/dev/null || true
        )
    fi

    if [[ -z "$BASE_INITRAMFS" ]]; then
        command -v "$cargo_bin" >/dev/null 2>&1 || die "cargo is required to pull ${BASE_IMAGE_NAME}"
        printf '[virtio-net-image] pulling %s\n' "$BASE_IMAGE_NAME"
        TGOS_IMAGE_EXTRACT_DIR="${TARGET_DIR}/axbuild/rootfs" \
        CARGO_TARGET_DIR="$TARGET_DIR" \
            "$cargo_bin" xtask image pull "$BASE_IMAGE_NAME"
        BASE_INITRAMFS=$(find_managed_initramfs)
    fi

    [[ -n "$BASE_INITRAMFS" ]] || die "managed ${BASE_IMAGE_NAME} was not found after image pull"
}

acquire_static_iperf3() {
    local source_dir
    local candidate
    local jobs
    local source_tmp

    if [[ -n "$IPERF3_BIN" ]]; then
        is_static_aarch64 "$IPERF3_BIN" || {
            die "IPERF3_BIN must be an executable static AArch64 binary: ${IPERF3_BIN}"
        }
        IPERF3_PATH="$IPERF3_BIN"
        return
    fi

    if is_static_aarch64 "$IPERF3_CACHE"; then
        IPERF3_PATH="$IPERF3_CACHE"
        return
    fi
    rm -f "$IPERF3_CACHE"

    if [[ -f "$SOURCE_ARCHIVE" ]]; then
        verify_sha256 "$IPERF3_SHA256" "$SOURCE_ARCHIVE"
    else
        printf '[virtio-net-image] downloading iperf %s\n' "$IPERF3_VERSION"
        source_tmp="${WORK_DIR}/iperf-source.tar.gz"
        download_file "$IPERF3_URL" "$source_tmp"
        verify_sha256 "$IPERF3_SHA256" "$source_tmp"
        mv -f "$source_tmp" "$SOURCE_ARCHIVE"
    fi

    mkdir -p "${WORK_DIR}/src"
    tar -xzf "$SOURCE_ARCHIVE" -C "${WORK_DIR}/src"
    source_dir="${WORK_DIR}/src/iperf-${IPERF3_VERSION}"

    jobs="${IPERF3_BUILD_JOBS:-$(nproc)}"
    (
        cd "$source_dir"
        ./configure \
            --host=aarch64-linux-gnu \
            --enable-static-bin \
            --disable-shared \
            --without-openssl
        make -j"$jobs"
    )

    candidate="${source_dir}/src/iperf3"
    is_static_aarch64 "$candidate" || {
        die "iperf build did not produce a static AArch64 executable: ${candidate}"
    }
    install -m 0755 "$candidate" "${WORK_DIR}/iperf3"
    mv -f "${WORK_DIR}/iperf3" "$IPERF3_CACHE"
    IPERF3_PATH="$IPERF3_CACHE"
}

extract_busybox() {
    local rootfs="$1"

    gzip -dc "$BASE_INITRAMFS" | (
        cd "$rootfs"
        cpio -idmu --no-absolute-filenames bin/busybox >/dev/null 2>&1
    )

    ln -s busybox "${rootfs}/bin/sh"
    [[ -x "${rootfs}/bin/busybox" ]] || die "official initramfs does not contain /bin/busybox"
    [[ -x "${rootfs}/bin/sh" ]] || die "official initramfs does not contain /bin/sh"
}

install_payload() {
    local rootfs="$1"
    local iperf3="$2"

    [[ -f "$GUEST_BENCH" ]] || die "guest benchmark script is missing: ${GUEST_BENCH}"
    install -d \
        "${rootfs}/bin" \
        "${rootfs}/sbin" \
        "${rootfs}/tmp" \
        "${rootfs}/usr/bin" \
        "${rootfs}/usr/sbin" \
        "${rootfs}/usr/local/bin"
    chmod 1777 "${rootfs}/tmp"
    install -D -m 0755 "$iperf3" "${rootfs}/usr/bin/iperf3"
    install -D -m 0755 "$GUEST_BENCH" "${rootfs}/usr/local/bin/axvisor-virtio-net-bench"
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
    echo "AXVISOR_VIRTIO_NET_BENCH_SETUP_FAIL reason=$1"
    exec /bin/sh -i
}

/bin/busybox mkdir -p /proc /sys /dev /dev/pts
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
/bin/busybox mount -t devpts devpts /dev/pts >/dev/null 2>&1 || true

if [ -x /bin/busybox ]; then
    /bin/busybox --install -s >/dev/null 2>&1
fi

if ! command -v ip >/dev/null 2>&1 \
    || ! command -v awk >/dev/null 2>&1 \
    || ! command -v mkdir >/dev/null 2>&1 \
    || ! command -v cat >/dev/null 2>&1; then
    setup_fail busybox_applets
fi

i=0
while ! ip link show eth0 >/dev/null 2>&1; do
    if [ "$i" -ge 30 ]; then
        setup_fail eth0_missing
    fi
    i=$((i + 1))
    /bin/busybox sleep 1
done

ip link set dev eth0 up || setup_fail eth0_up
ip addr add "${guest_ip}/24" dev eth0 || setup_fail eth0_address

if [ ! -x /usr/bin/iperf3 ]; then
    setup_fail iperf3_missing
fi

if [ "$role" = server ]; then
    /usr/bin/iperf3 -s --format g &
    server_pid=$!
    /bin/busybox sleep 1
    /bin/busybox kill -0 "$server_pid" 2>/dev/null || setup_fail iperf3_server_exited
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
        find . -print0 \
            | LC_ALL=C sort -z \
            | cpio --null -H newc --owner=0:0 -o 2>/dev/null \
            | gzip -9 -n
    ) >"$output"
    [[ -s "$output" ]] || die "failed to create initramfs: ${output}"
}

prepare() {
    local rootfs
    local iperf3
    local output_vm1="${OUTPUT_DIR}/initramfs-vm1.cpio.gz"
    local output_vm2="${OUTPUT_DIR}/initramfs-vm2.cpio.gz"

    require_command cpio
    require_command gzip
    require_command nproc
    require_command readelf
    require_command sha256sum
    require_command tar

    mkdir -p "$OUTPUT_DIR" "$CACHE_DIR"
    WORK_DIR=$(mktemp -d "${CACHE_DIR}/prepare.XXXXXX")
    TMP_VM1="${output_vm1}.tmp.$$"
    TMP_VM2="${output_vm2}.tmp.$$"
    rootfs="${WORK_DIR}/rootfs"
    mkdir -p "$rootfs"

    ensure_base_initramfs
    acquire_static_iperf3
    iperf3="$IPERF3_PATH"
    extract_busybox "$rootfs"
    install_payload "$rootfs" "$iperf3"

    write_init "$rootfs" server 10.0.2.15
    pack_image "$rootfs" "$TMP_VM1"

    write_init "$rootfs" client 10.0.2.16
    pack_image "$rootfs" "$TMP_VM2"

    mv -f "$TMP_VM1" "$output_vm1"
    mv -f "$TMP_VM2" "$output_vm2"
    TMP_VM1=""
    TMP_VM2=""
    rm -rf "$WORK_DIR"
    WORK_DIR=""

    printf '[virtio-net-image] %s %s\n' \
        "$(sha256sum "$output_vm1" | awk '{print $1}')" "$output_vm1"
    printf '[virtio-net-image] %s %s\n' \
        "$(sha256sum "$output_vm2" | awk '{print $1}')" "$output_vm2"
}

case "${1:-prepare}" in
    prepare)
        prepare
        ;;
    -h|--help|help)
        usage
        ;;
    *)
        usage >&2
        die "unsupported command: $1"
        ;;
esac
