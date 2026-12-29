#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
set -eu
umask 022

fail() {
  printf 'industrial-tiered build: %s\n' "$1" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

require_file() {
  [ -f "$2" ] || fail "$1 is not a file: $2"
}

require_dir() {
  [ -d "$2" ] || fail "$1 is not a directory: $2"
}

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
  printf 'Usage: %s OUTPUT_DIRECTORY\n' "$0" >&2
  exit 2
fi

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo=$(CDPATH= cd -- "$script_dir/../../../../.." && pwd)

: "${IMAGE:?IMAGE must point to the Linux Image}"
: "${BUSYBOX:?BUSYBOX must point to a static BusyBox binary}"
: "${ZEPHYR_BASE:?ZEPHYR_BASE must point to the Zephyr source tree}"
: "${OPENPLC_SRC:?OPENPLC_SRC must point to the OpenPLC Runtime v4 source tree}"
: "${STRUCPP_SRC:?STRUCPP_SRC must point to the STruC++ source tree}"
: "${ARM64_DEPS:?ARM64_DEPS must point to unpacked arm64 runtime dependencies}"
export ZEPHYR_BASE
if [ -n "${CROSS_COMPILE:-}" ]; then
  export CROSS_COMPILE
fi

linux_cc=${LINUX_CC:-aarch64-linux-gnu-gcc}
linux_cxx=${LINUX_CXX:-}
if [ -z "$linux_cxx" ]; then
  case "$linux_cc" in
    *-gcc) linux_cxx="${linux_cc%gcc}g++" ;;
    *-gcc-*)
      linux_cc_prefix=${linux_cc%-gcc-*}
      linux_cc_suffix=${linux_cc##*-gcc-}
      linux_cxx="${linux_cc_prefix}-g++-${linux_cc_suffix}"
      ;;
    *)
      linux_cxx=aarch64-linux-gnu-g++
      ;;
  esac
fi

require_dir OPENPLC_SRC "$OPENPLC_SRC"
require_dir STRUCPP_SRC "$STRUCPP_SRC"
require_dir ARM64_DEPS "$ARM64_DEPS"
openplc_src=$(CDPATH= cd -- "$OPENPLC_SRC" && pwd)
strucpp_src=$(CDPATH= cd -- "$STRUCPP_SRC" && pwd)
arm64_deps=$(CDPATH= cd -- "$ARM64_DEPS" && pwd)

linux_main=$repo/apps/linux/industrial-tiered/main.c
log_receiver_src=$repo/apps/linux/industrial-tiered/log_receiver.c
common_loop=$repo/apps/common/industrial-tiered/loop.c
tier_bg=$repo/apps/common/industrial-tiered/tier_bg.c
common_include=$repo/apps/common/industrial-tiered/include
program_build=$repo/apps/linux/industrial-tiered/plc/build.sh
runtime_build_script=$script_dir/build-runtime.sh
zephyr_module=$repo/apps/zephyr/ivshmem
zephyr_app=${ZEPHYR_APP:-$repo/apps/zephyr/ivshmem/samples/industrial-tiered}
init_script=$script_dir/init.sh
run_kvm_script=$script_dir/run-kvm.sh

require_file IMAGE "$IMAGE"
require_file BUSYBOX "$BUSYBOX"
require_dir ZEPHYR_BASE "$ZEPHYR_BASE"
require_file "Linux main" "$linux_main"
require_file "Linux log receiver" "$log_receiver_src"
require_file "common loop.c" "$common_loop"
require_file "common tier_bg.c" "$tier_bg"
require_dir "common include" "$common_include"
require_file "program build script" "$program_build"
require_file "runtime build script" "$runtime_build_script"
require_dir "ivshmem module" "$zephyr_module"
require_dir "Zephyr industrial-tiered app" "$zephyr_app"
require_file "Linux init script" "$init_script"
require_file "KVM runner script" "$run_kvm_script"

require_command cmake
require_command git
require_command pkg-config
require_command "$linux_cc"
require_command "$linux_cxx"
require_command cpio
require_command gzip
require_command dtc
require_command fdtget
require_command fdtput
require_command sha256sum
require_command find
require_command sort

strucpp_expected_commit=1c148d1924bb2925f6598fd1fc8a9df18542d53f
strucpp_commit=$(git -C "$strucpp_src" rev-parse HEAD 2>/dev/null) ||
  fail "cannot read STRUCPP_SRC HEAD: $strucpp_src"
[ "$strucpp_commit" = "$strucpp_expected_commit" ] ||
  fail "STRUCPP_SRC HEAD mismatch: actual=$strucpp_commit expected=$strucpp_expected_commit"

case "$1" in
  /) fail "invalid output directory: $1" ;;
esac
mkdir -p "$1" || fail "cannot create output directory: $1"
output=$(CDPATH= cd -- "$1" && pwd) ||
  fail "cannot resolve output directory: $1"

work=$(mktemp -d "${TMPDIR:-/tmp}/industrial-tiered-build.XXXXXX") ||
  fail "cannot create build directory"
work=$(CDPATH= cd -- "$work" && pwd) ||
  fail "cannot resolve build directory"

cleanup() {
  if [ -n "${work:-}" ] && [ -d "$work" ]; then
    rm -rf -- "$work"
  fi
}

trap cleanup 0
trap 'exit 130' 2
trap 'exit 129' 1
trap 'exit 143' 15

initramfs_root=$work/initramfs-root
OPENPLC_SRC="$openplc_src" \
ARM64_DEPS="$arm64_deps" \
LINUX_CC="$linux_cc" \
LINUX_CXX="$linux_cxx" \
sh "$runtime_build_script" "$initramfs_root" ||
  fail "runtime root filesystem build failed"
require_file "runtime plc_main" "$initramfs_root/build/plc_main"

linux_obj_dir=$work/linux-obj
mkdir -p "$linux_obj_dir"
linux_main_obj=$linux_obj_dir/main.o
common_loop_obj=$linux_obj_dir/loop.o
tier_bg_obj=$linux_obj_dir/tier_bg.o

# Compile the Linux application objects for inclusion in the dlopen'd program
# library. The background load object requires GNU C11 and pthread support.
"$linux_cc" -fPIC -O2 -I"$common_include" \
  -c "$linux_main" -o "$linux_main_obj" ||
  fail "cannot compile Linux main.c"
"$linux_cc" -fPIC -O2 -I"$common_include" \
  -c "$common_loop" -o "$common_loop_obj" ||
  fail "cannot compile common loop.c"
"$linux_cc" -O2 -fPIC -pthread -std=gnu11 -I"$common_include" \
  -c "$tier_bg" -o "$tier_bg_obj" ||
  fail "cannot compile common tier_bg.c"

log_receiver_bin=$work/log_receiver
"$linux_cc" -O2 "$log_receiver_src" -o "$log_receiver_bin" ||
  fail "cannot compile log_receiver.c"

program_so=$initramfs_root/build/libplc_bench.so
(
  cd "$repo" || exit 125
  CROSS_COMPILE= \
  CC="$linux_cc" \
  CXX="$linux_cxx" \
  sh "$program_build" \
    "$openplc_src" \
    "$strucpp_src" \
    "$program_so" \
    "$linux_main_obj" \
    "$common_loop_obj" \
    "$tier_bg_obj"
) || fail "ST program build failed"
require_file "linked program library" "$program_so"

configure_zephyr() {
  build_dir=$1
  board=$2
  if command -v ninja >/dev/null 2>&1; then
    cmake -S "$zephyr_app" -B "$build_dir" -G Ninja \
      "-DBOARD=$board" \
      "-DZEPHYR_MODULES=$zephyr_module" \
      "-DBUILD_VERSION=30bef2a"
  else
    cmake -S "$zephyr_app" -B "$build_dir" \
      "-DBOARD=$board" \
      "-DZEPHYR_MODULES=$zephyr_module" \
      "-DBUILD_VERSION=30bef2a"
  fi
  cmake --build "$build_dir"
}

build_axvisor=$work/build-axvisor
build_kvm=$work/build-kvm
configure_zephyr "$build_axvisor" orangepi_5_plus_rk3588
configure_zephyr "$build_kvm" qemu_cortex_a53

fdt_node_exists() {
  fdtget -p "$1" "$2" >/dev/null 2>&1
}

clean_zephyr_dtb() {
  source_dts=$1
  target_dtb=$2
  dtc -q -I dts -O dtb -o "$target_dtb" "$source_dts"

  if fdt_node_exists "$target_dtb" /serial@9000000; then
    fdtput -r "$target_dtb" /serial@9000000
  fi

  pci_removed=0
  for node in /pci@b000000 /soc/pci@b000000 /pcie@b000000 /soc/pcie@b000000; do
    if fdt_node_exists "$target_dtb" "$node"; then
      fdtput -r "$target_dtb" "$node"
      pci_removed=1
    fi
  done
  [ "$pci_removed" -eq 1 ] || fail "Zephyr DTB lacks a compile-time PCI host node"

  chosen_props=$(fdtget -p "$target_dtb" /chosen 2>/dev/null || true)
  for prop in $chosen_props; do
    case "$prop" in
      zephyr,*) fdtput -d "$target_dtb" /chosen "$prop" ;;
    esac
  done

  for node in /serial@9000000 /pci@b000000 /soc/pci@b000000 /pcie@b000000 /soc/pcie@b000000; do
    if fdt_node_exists "$target_dtb" "$node"; then
      fail "Zephyr DTB retains removed node $node"
    fi
  done

  chosen_remaining=$(fdtget -p "$target_dtb" /chosen 2>/dev/null || true)
  for prop in $chosen_remaining; do
    case "$prop" in
      zephyr,*) fail "Zephyr DTB retains chosen property $prop" ;;
    esac
  done

  for node in /interrupt-controller@fe600000 /memory@40000000 /serial@feb50000; do
    fdt_node_exists "$target_dtb" "$node" ||
      fail "Zephyr DTB lacks required node $node"
  done
}

stage=$work/stage
mkdir -p "$stage/linux" "$stage/zephyr/axvisor" "$stage/zephyr/kvm"
install -m 0644 "$IMAGE" "$stage/linux/Image"
install -m 0644 "$build_axvisor/zephyr/zephyr.bin" \
  "$stage/zephyr/axvisor/zephyr.bin"
install -m 0644 "$build_kvm/zephyr/zephyr.elf" \
  "$stage/zephyr/kvm/zephyr.elf"
install -m 0755 "$run_kvm_script" "$stage/run-kvm.sh"
clean_zephyr_dtb "$build_axvisor/zephyr/zephyr.dts" \
  "$stage/zephyr/axvisor/zephyr.dtb"

mkdir -p "$initramfs_root/bin" "$initramfs_root/dev" \
  "$initramfs_root/proc" "$initramfs_root/sys"
install -m 0755 "$BUSYBOX" "$initramfs_root/bin/busybox"
install -m 0755 "$log_receiver_bin" "$initramfs_root/bin/log_receiver"
ln -s busybox "$initramfs_root/bin/sh"
ln -s busybox "$initramfs_root/bin/mount"
ln -s busybox "$initramfs_root/bin/cat"
ln -s busybox "$initramfs_root/bin/sleep"
ln -s busybox "$initramfs_root/bin/poweroff"
ln -s busybox "$initramfs_root/bin/mkdir"
install -m 0755 "$init_script" "$initramfs_root/init"

initramfs_cpio=$work/initramfs.cpio
device_cpio=$work/devices.cpio
dev_nodes_packed=0
if mknod "$initramfs_root/dev/console" c 5 1 2>/dev/null &&
  mknod "$initramfs_root/dev/null" c 1 3 2>/dev/null; then
  chmod 0600 "$initramfs_root/dev/console"
  chmod 0666 "$initramfs_root/dev/null"
  dev_nodes_packed=1
else
  rm -f "$initramfs_root/dev/console" "$initramfs_root/dev/null"
fi

(
  cd "$initramfs_root"
  find . -print | LC_ALL=C sort | cpio -o -H newc 2>/dev/null
) > "$initramfs_cpio" || fail "cannot pack runtime initramfs"

if [ "$dev_nodes_packed" -eq 1 ]; then
  gzip -9 < "$initramfs_cpio" > "$stage/linux/initramfs.cpio.gz"
else
  emit_newc_device() {
    name=$1
    ino=$2
    mode=$3
    rdevmajor=$4
    rdevminor=$5
    namesize=$(( ${#name} + 1 ))
    padding=$(( (4 - (110 + namesize) % 4) % 4 ))
    printf '070701%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x' \
      "$ino" "$mode" 0 0 1 0 0 0 0 "$rdevmajor" "$rdevminor" "$namesize" 0
    printf '%s' "$name"
    zeros=$((1 + padding))
    while [ "$zeros" -gt 0 ]; do
      printf '\000'
      zeros=$((zeros - 1))
    done
  }

  {
    emit_newc_device dev/console 1 8576 5 1
    emit_newc_device dev/null 2 8630 1 3
    emit_newc_device TRAILER!!! 0 0 0 0
  } > "$device_cpio"
  device_size=$(wc -c < "$device_cpio")
  device_padding=$(( (512 - device_size % 512) % 512 ))
  if [ "$device_padding" -gt 0 ]; then
    dd if=/dev/zero bs=1 count="$device_padding" 2>/dev/null >> "$device_cpio"
  fi
  cat "$initramfs_cpio" "$device_cpio" > "$work/merged-initramfs.cpio"
  gzip -9 < "$work/merged-initramfs.cpio" > "$stage/linux/initramfs.cpio.gz"
fi

(
  cd "$stage"
  sha256sum \
    linux/Image \
    linux/initramfs.cpio.gz \
    run-kvm.sh \
    zephyr/axvisor/zephyr.bin \
    zephyr/axvisor/zephyr.dtb \
    zephyr/kvm/zephyr.elf > SHA256SUMS
)

mkdir -p "$output/linux" "$output/zephyr/axvisor" "$output/zephyr/kvm"
install -m 0644 "$stage/linux/Image" "$output/linux/Image"
install -m 0644 "$stage/linux/initramfs.cpio.gz" \
  "$output/linux/initramfs.cpio.gz"
install -m 0644 "$stage/zephyr/axvisor/zephyr.bin" \
  "$output/zephyr/axvisor/zephyr.bin"
install -m 0644 "$stage/zephyr/axvisor/zephyr.dtb" \
  "$output/zephyr/axvisor/zephyr.dtb"
install -m 0644 "$stage/zephyr/kvm/zephyr.elf" \
  "$output/zephyr/kvm/zephyr.elf"
install -m 0755 "$stage/run-kvm.sh" "$output/run-kvm.sh"
install -m 0644 "$stage/SHA256SUMS" "$output/SHA256SUMS"

printf 'INDUSTRIAL_TIERED_BUILD_OK path=%s\n' "$output"
