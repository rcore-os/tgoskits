#!/bin/sh
set -eu

: "${AXBUILD_TARGET_DIR:?host_prepare did not provide AXBUILD_TARGET_DIR}"
: "${AXVISOR_IVC_LINUX_KDIR:?set AXVISOR_IVC_LINUX_KDIR to the prepared Linux KDIR}"
: "${AXVISOR_IVC_LINUX_IMAGE:?set AXVISOR_IVC_LINUX_IMAGE to the matching arm64 Image}"
: "${AXVISOR_IVC_LINUX_RELEASE:?set AXVISOR_IVC_LINUX_RELEASE to the KDIR kernel.release value}"
: "${AXVISOR_IVC_LINUX_CROSS_COMPILE:?set AXVISOR_IVC_LINUX_CROSS_COMPILE to the arm64 Linux toolchain prefix}"
: "${AXVISOR_IVC_BUSYBOX:?set AXVISOR_IVC_BUSYBOX to an AArch64 BusyBox binary}"
: "${AXVISOR_IVC_MUSL_CC:?set AXVISOR_IVC_MUSL_CC to aarch64-linux-musl-gcc}"
: "${AXVISOR_IVC_MUSL_AR:?set AXVISOR_IVC_MUSL_AR to aarch64-linux-musl-ar}"
: "${AXVISOR_IVC_ZEPHYR_CROSS_COMPILE:?set AXVISOR_IVC_ZEPHYR_CROSS_COMPILE to the Zephyr compiler prefix}"
: "${ZEPHYR_BASE:?set ZEPHYR_BASE to the prepared Zephyr source tree}"

workspace=$(pwd -P)
case_rel=test-suit/axvisor/qemu/aarch64/ivshmem-mix
client_dir="$workspace/$case_rel/client"
artifact_dir="$AXBUILD_TARGET_DIR/axbuild/axvisor/qemu/aarch64/ivshmem-mix"

require_absolute_dir() {
    name=$1
    value=$2
    case "$value" in
        /*) ;;
        *)
            echo "$name must be an absolute path: $value" >&2
            exit 1
            ;;
    esac
    if [ ! -d "$value" ]; then
        echo "$name is not a directory: $value" >&2
        exit 1
    fi
}

require_absolute_file() {
    name=$1
    value=$2
    case "$value" in
        /*) ;;
        *)
            echo "$name must be an absolute path: $value" >&2
            exit 1
            ;;
    esac
    if [ ! -s "$value" ]; then
        echo "$name is missing or empty: $value" >&2
        exit 1
    fi
}

require_command() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "missing required command: $1" >&2
        exit 1
    fi
}

require_kconfig() {
    if ! grep -qx "$1" "$linux_kdir/.config"; then
        echo "Linux KDIR $linux_kdir is missing required config $1" >&2
        exit 1
    fi
}

case "$AXBUILD_TARGET_DIR" in
    /*) ;;
    *)
        echo "AXBUILD_TARGET_DIR must be absolute: $AXBUILD_TARGET_DIR" >&2
        exit 1
        ;;
esac

linux_kdir=$AXVISOR_IVC_LINUX_KDIR
linux_image=$AXVISOR_IVC_LINUX_IMAGE
busybox=$AXVISOR_IVC_BUSYBOX
musl_loader=${AXVISOR_IVC_MUSL_LOADER:-}
musl_cc=$AXVISOR_IVC_MUSL_CC
musl_ar=$AXVISOR_IVC_MUSL_AR
linux_cross=$AXVISOR_IVC_LINUX_CROSS_COMPILE
zephyr_cross=$AXVISOR_IVC_ZEPHYR_CROSS_COMPILE

require_absolute_dir AXVISOR_IVC_LINUX_KDIR "$linux_kdir"
require_absolute_file AXVISOR_IVC_LINUX_IMAGE "$linux_image"
require_absolute_file AXVISOR_IVC_BUSYBOX "$busybox"
require_absolute_file AXVISOR_IVC_MUSL_CC "$musl_cc"
require_absolute_file AXVISOR_IVC_MUSL_AR "$musl_ar"
require_absolute_dir ZEPHYR_BASE "$ZEPHYR_BASE"

if [ -d "$ZEPHYR_BASE/.west" ]; then
    west_workspace=$ZEPHYR_BASE
elif [ -d "$(dirname "$ZEPHYR_BASE")/.west" ]; then
    west_workspace=$(dirname "$ZEPHYR_BASE")
else
    echo "ZEPHYR_BASE is not inside a west workspace: $ZEPHYR_BASE" >&2
    exit 1
fi

case "$linux_cross" in
    /*) linux_cross_gcc="${linux_cross}gcc" ;;
    *) linux_cross_gcc=$(command -v "${linux_cross}gcc" || true) ;;
esac
if [ -z "$linux_cross_gcc" ] || [ ! -x "$linux_cross_gcc" ]; then
    echo "AXVISOR_IVC_LINUX_CROSS_COMPILE does not resolve to gcc: $linux_cross" >&2
    exit 1
fi

case "$zephyr_cross" in
    /*) zephyr_cross_gcc="${zephyr_cross}gcc" ;;
    *) zephyr_cross_gcc=$(command -v "${zephyr_cross}gcc" || true) ;;
esac
if [ -z "$zephyr_cross_gcc" ] || [ ! -x "$zephyr_cross_gcc" ]; then
    echo "AXVISOR_IVC_ZEPHYR_CROSS_COMPILE does not resolve to gcc: $zephyr_cross" >&2
    exit 1
fi

for command in \
    awk cargo cmake cp dirname dtc fdtget fdtput grep head install make mktemp ninja readelf sed \
    sha256sum
do
    require_command "$command"
done

west_path=$(command -v west || true)
if [ -z "$west_path" ]; then
    echo "missing required command: west" >&2
    exit 1
fi
if [ "$(head -c 2 "$west_path")" = "#!" ]; then
    west_shebang=$(sed -n '1p' "$west_path")
    case "$west_shebang" in
        '#!'*python*)
            require_command python3
            ;;
    esac
fi

for input in \
    "$client_dir/pairwise.c" \
    "$client_dir/CMakeLists.txt" \
    "$client_dir/prj.conf" \
    "$workspace/apps/common/ivc/include/ivc.h" \
    "$workspace/apps/starry/ivshmem/src/starry_axivc.c" \
    "$workspace/apps/linux/ivshmem/bar2-wb/Kbuild" \
    "$workspace/apps/linux/ivshmem/bar2-wb/ivshmem.c" \
    "$ZEPHYR_BASE/VERSION"
do
    if [ ! -s "$input" ]; then
        echo "missing required source input: $input" >&2
        exit 1
    fi
done

if [ ! -f "$linux_kdir/include/config/kernel.release" ]; then
    echo "Linux KDIR has no include/config/kernel.release: $linux_kdir" >&2
    exit 1
fi
linux_release=$(sed -n '1p' "$linux_kdir/include/config/kernel.release")
if [ "$linux_release" != "$AXVISOR_IVC_LINUX_RELEASE" ]; then
    echo "Linux release mismatch: KDIR=$linux_release AXVISOR_IVC_LINUX_RELEASE=$AXVISOR_IVC_LINUX_RELEASE" >&2
    exit 1
fi

for symbol in \
    CONFIG_ARM64=y \
    CONFIG_MODULES=y \
    CONFIG_PCI=y \
    CONFIG_PCI_HOST_GENERIC=y \
    CONFIG_PCI_MSI=y \
    CONFIG_DEVTMPFS=y
do
    require_kconfig "$symbol"
done

mkdir -p "$artifact_dir"
work_dir=$(mktemp -d "$artifact_dir/prepare.XXXXXX")
trap 'rm -rf "$work_dir"' EXIT HUP INT TERM

mkdir -p \
    "$work_dir/configs" \
    "$work_dir/linux" \
    "$work_dir/starry" \
    "$work_dir/zephyr"

# StarryOS peer 2: kernel from this checkout, then the common workload linked
# with the public Starry adapter.
CARGO_TARGET_DIR="$AXBUILD_TARGET_DIR" \
    cargo xtask starry build \
        --config "$case_rel/guest-build.toml" \
        --smp 1
starry_kernel="$AXBUILD_TARGET_DIR/aarch64-unknown-none-softfloat/release/starryos.bin"
if [ ! -s "$starry_kernel" ]; then
    echo "missing StarryOS AArch64 binary: $starry_kernel" >&2
    exit 1
fi

"$musl_cc" \
    -std=c11 \
    -O2 \
    -Wall \
    -Wextra \
    -Wpedantic \
    -fno-common \
    -D_POSIX_C_SOURCE=200809L \
    -DIVC_LOCAL_PEER_ID=2 \
    -I"$workspace/apps/common/ivc/include" \
    -I"$workspace/apps/zephyr/ivshmem/samples/common" \
    -I"$workspace/apps/starry/ivshmem/src" \
    "$client_dir/pairwise.c" \
    "$workspace/apps/starry/ivshmem/src/starry_axivc.c" \
    -static \
    -no-pie \
    -Wl,--gc-sections \
    -o "$work_dir/starry/init"

starry_stage="$work_dir/starry/initramfs"
mkdir -p "$starry_stage/dev"
install -m 0755 "$work_dir/starry/init" "$starry_stage/init"
CARGO_TARGET_DIR="$AXBUILD_TARGET_DIR" \
    cargo xtask image pack-initramfs \
        "$starry_stage" \
        "$work_dir/starry/initramfs-aarch64.cpio.gz" \
        --gzip

# Zephyr peer 1: the client CMake file supplies the common source and module.
# The overlay maps the compile-time PCI consumer to the AxVisor guest ECAM;
# the CFG file sizes the dynamic ITS interrupt table.
mkdir -p "$work_dir/zephyr/build"
(
    cd "$west_workspace"
    unset ZEPHYR_SDK_INSTALL_DIR
    ZEPHYR_BASE="$ZEPHYR_BASE" \
    ZEPHYR_TOOLCHAIN_VARIANT=cross-compile \
    CROSS_COMPILE="$zephyr_cross" \
        west build \
            -p always \
            -b qemu_cortex_a53 \
            -d "$work_dir/zephyr/build" \
            "$client_dir" \
            -- \
            -DDTC_OVERLAY_FILE="$workspace/$case_rel/zephyr/qemu_cortex_a53_axvisor.overlay" \
            -DEXTRA_CONF_FILE="$workspace/$case_rel/zephyr/qemu_cortex_a53_axvisor.conf"
)

zephyr_elf="$work_dir/zephyr/build/zephyr/zephyr.elf"
zephyr_bin="$work_dir/zephyr/build/zephyr/zephyr.bin"
zephyr_dts="$work_dir/zephyr/build/zephyr/zephyr.dts"
for input in "$zephyr_elf" "$zephyr_bin" "$zephyr_dts"; do
    if [ ! -s "$input" ]; then
        echo "missing Zephyr build artifact: $input" >&2
        exit 1
    fi
done

zephyr_entry=$(readelf -h "$zephyr_elf" |
    sed -n 's/^ *Entry point address: *//p' | sed -n '1p')
zephyr_load=$(readelf -W -l "$zephyr_elf" |
    awk '$1 == "LOAD" {print $4; exit}')
zephyr_vaddr=$(readelf -W -l "$zephyr_elf" |
    awk '$1 == "LOAD" {print $3; exit}')
if [ -z "$zephyr_entry" ] || [ -z "$zephyr_load" ] || [ -z "$zephyr_vaddr" ]; then
    echo "cannot parse Zephyr ELF entry/load address: $zephyr_elf" >&2
    exit 1
fi
if [ "$((zephyr_load))" -ne "$((zephyr_vaddr))" ]; then
    echo "Zephyr first LOAD physical/virtual addresses differ: $zephyr_load/$zephyr_vaddr" >&2
    exit 1
fi
zephyr_entry=$(printf '0x%x' "$((zephyr_entry))")
zephyr_load=$(printf '0x%x' "$((zephyr_load))")

cp "$zephyr_elf" "$work_dir/zephyr/zephyr.elf"
cp "$zephyr_bin" "$work_dir/zephyr/zephyr.bin"
dtc -I dts -O dtb -o "$work_dir/zephyr/zephyr-runtime.dtb" "$zephyr_dts"

# The Zephyr image contains its compile-time PCI host for driver linkage.
# AxVisor installs the resolved runtime host itself, so the guest DTB template
# must not retain that node. The overlay changes the original node's reg
# property, so its stock address-derived node name remains pcie@4010000000.
pcie_node_found=0
for node in \
    /soc/pcie@4010000000 \
    /soc/pcie@b000000 \
    /pcie@b000000
do
    if fdtget -p "$work_dir/zephyr/zephyr-runtime.dtb" "$node" >/dev/null 2>&1; then
        fdtput -r "$work_dir/zephyr/zephyr-runtime.dtb" "$node"
        pcie_node_found=1
    fi
done
if [ "$pcie_node_found" -ne 1 ]; then
    echo "Zephyr runtime DTB has no expected QEMU PCI node at 0x0b000000" >&2
    exit 1
fi

# Zephyr's chosen properties are compile-time software selectors, not firmware
# bindings consumed by AxVisor. In particular, zephyr,console is a fixed-width
# phandle that is invalid in the copied runtime tree. Preserve the physical
# nodes, remove every Zephyr-only selector, and publish the standard PL011
# console selector in their place.
runtime_dtb="$work_dir/zephyr/zephyr-runtime.dtb"
if ! fdtget -p "$runtime_dtb" /chosen >/dev/null 2>&1; then
    echo "Zephyr runtime DTB has no /chosen node" >&2
    exit 1
fi
for property in $(fdtget -p "$runtime_dtb" /chosen); do
    case "$property" in
        zephyr,*)
            fdtput -d "$runtime_dtb" /chosen "$property"
            ;;
    esac
done
for property in $(fdtget -p "$runtime_dtb" /chosen); do
    case "$property" in
        zephyr,*)
            echo "failed to remove Zephyr chosen property $property" >&2
            exit 1
            ;;
    esac
done
fdtput -t s "$runtime_dtb" /chosen stdout-path "/soc/uart@9000000"

for node in \
    /soc/interrupt-controller@8000000 \
    /soc/interrupt-controller@8000000/its@8080000 \
    /soc/uart@9000000 \
    /soc/memory@40000000
do
    if ! fdtget -p "$runtime_dtb" "$node" >/dev/null 2>&1; then
        echo "Zephyr runtime DTB lacks required QEMU node $node" >&2
        exit 1
    fi
done

# Linux peer 3: build liblinux_ivc.a, the matching out-of-tree WB module, and
# the common workload. The initramfs carries BusyBox, its optional musl loader,
# the matching module, and the static workload.
linux_target="$work_dir/linux-target"
mkdir -p "$linux_target"
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$musl_cc" \
CC_aarch64_unknown_linux_musl="$musl_cc" \
AR_aarch64_unknown_linux_musl="$musl_ar" \
RUSTFLAGS="-C target-feature=+crt-static" \
    cargo build \
        --release \
        --package linux-ivshmem-subscriber \
        --lib \
        --target aarch64-unknown-linux-musl \
        --target-dir "$linux_target"

linux_lib="$linux_target/aarch64-unknown-linux-musl/release/liblinux_ivc.a"
if [ ! -s "$linux_lib" ]; then
    echo "missing matching Linux C ABI static library: $linux_lib" >&2
    exit 1
fi

"$musl_cc" \
    -std=c11 \
    -O2 \
    -Wall \
    -Wextra \
    -Wpedantic \
    -fno-common \
    -D_POSIX_C_SOURCE=200809L \
    -DIVC_LOCAL_PEER_ID=3 \
    -I"$workspace/apps/common/ivc/include" \
    "$client_dir/pairwise.c" \
    "$linux_lib" \
    -static \
    -no-pie \
    -Wl,--gc-sections \
    -o "$work_dir/linux/ivshmem-pairwise-linux"

module_build="$work_dir/linux-module"
mkdir -p "$module_build"
cp "$workspace/apps/linux/ivshmem/bar2-wb/Kbuild" "$module_build/Kbuild"
cp "$workspace/apps/linux/ivshmem/bar2-wb/ivshmem.c" "$module_build/ivshmem.c"
make \
    -C "$linux_kdir" \
    ARCH=arm64 \
    CROSS_COMPILE="$linux_cross" \
    M="$module_build" \
    modules
if [ ! -s "$module_build/ivshmem.ko" ]; then
    echo "Linux KDIR did not produce a matching ivshmem.ko: $module_build" >&2
    exit 1
fi

linux_stage="$work_dir/linux/initramfs"
mkdir -p "$linux_stage/bin" "$linux_stage/dev" "$linux_stage/etc" "$linux_stage/lib" \
    "$linux_stage/lib/modules" "$linux_stage/proc" "$linux_stage/root" "$linux_stage/sys" \
    "$linux_stage/tmp"
install -m 0755 "$busybox" "$linux_stage/bin/busybox"
if readelf -l "$busybox" 2>/dev/null |
    grep -q 'Requesting program interpreter'
then
    if [ -z "$musl_loader" ]; then
        echo "AXVISOR_IVC_BUSYBOX is dynamic; set AXVISOR_IVC_MUSL_LOADER" >&2
        exit 1
    fi
    require_absolute_file AXVISOR_IVC_MUSL_LOADER "$musl_loader"
    install -m 0755 "$musl_loader" "$linux_stage/lib/ld-musl-aarch64.so.1"
fi
install -m 0644 "$module_build/ivshmem.ko" "$linux_stage/lib/modules/ivshmem.ko"
install -m 0755 "$work_dir/linux/ivshmem-pairwise-linux" "$linux_stage/bin/ivshmem-pairwise-linux"
install -m 0755 "$workspace/$case_rel/linux-init.sh" "$linux_stage/init"
printf '%s\n' "$linux_release" >"$linux_stage/etc/ivc-linux-release"
CARGO_TARGET_DIR="$AXBUILD_TARGET_DIR" \
    cargo xtask image pack-initramfs \
        "$linux_stage" \
        "$work_dir/linux/initramfs-aarch64.cpio.gz" \
        --gzip

cat >"$work_dir/configs/peer-1-zephyr.toml" <<EOF
[base]
id = 2
name = "zephyr-ivshmem-mix-peer-1"
guest_type = "virtualized"
cpu_num = 1
phys_cpu_ids = [0]

[kernel]
entry_point = $zephyr_entry
kernel_path = "$artifact_dir/zephyr/zephyr.bin"
kernel_load_addr = $zephyr_load
dtb_load_addr = 0x4700_0000
dtb_path = "$artifact_dir/zephyr/zephyr-runtime.dtb"
memory_regions = [
  [0x4000_0000, 0x0800_0000, 0x7, 0],
]

[devices]
passthrough = []
disabled = [
  { path = "/virtio_mmio@a003000" },
  { path = "/virtio_mmio@a003200" },
  { path = "/virtio_mmio@a003400" },
  { path = "/virtio_mmio@a003600" },
  { path = "/virtio_mmio@a003800" },
  { path = "/virtio_mmio@a003a00" },
  { path = "/virtio_mmio@a003c00" },
  { path = "/virtio_mmio@a003e00" },
  { path = "/pcie@10000000" },
]

[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
link_id = 9
peer_id = 1
max_peers = 4
common_size = 0
output_size = 0x18000
message_lanes = true
bar2_cache = "write-back"
EOF

cat >"$work_dir/configs/peer-3-linux.toml" <<EOF
[base]
id = 4
name = "linux-ivshmem-mix-peer-3"
guest_type = "virtualized"
cpu_num = 1
phys_cpu_ids = [3]

[kernel]
entry_point = 0x8020_0000
kernel_path = "$linux_image"
kernel_load_addr = 0x8020_0000
dtb_load_addr = 0x8000_0000
ramdisk_path = "$artifact_dir/initramfs-linux-aarch64.cpio.gz"
ramdisk_load_addr = 0x8400_0000
cmdline = "console=ttyAMA0 rdinit=/init devtmpfs.mount=1 loglevel=7 initcall_blacklist=ahci_pci_driver_init,virtio_pci_driver_init axvisor.ivc_case=linux-ivshmem-mix"
memory_regions = [
  [0x8000_0000, 0x1000_0000, 0x7, 0],
]

[devices]
passthrough = []
disabled = [
  { path = "/virtio_mmio@a003000" },
  { path = "/virtio_mmio@a003200" },
  { path = "/virtio_mmio@a003400" },
  { path = "/virtio_mmio@a003600" },
  { path = "/virtio_mmio@a003800" },
  { path = "/virtio_mmio@a003a00" },
  { path = "/virtio_mmio@a003c00" },
  { path = "/virtio_mmio@a003e00" },
  { path = "/pcie@10000000" },
]

[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
link_id = 9
peer_id = 3
max_peers = 4
common_size = 0
output_size = 0x18000
message_lanes = true
bar2_cache = "write-back"
EOF

cat >"$work_dir/prepare-manifest.txt" <<EOF
linux_kdir=$linux_kdir
linux_release=$linux_release
linux_image=$linux_image
linux_image_sha256=$(sha256sum "$linux_image" | awk '{print $1}')
busybox=$busybox
busybox_sha256=$(sha256sum "$busybox" | awk '{print $1}')
zephyr_base=$ZEPHYR_BASE
zephyr_entry=$zephyr_entry
zephyr_load=$zephyr_load
EOF

mkdir -p "$artifact_dir/configs" "$artifact_dir/zephyr"
install -m 0644 "$work_dir/configs/peer-1-zephyr.toml" "$artifact_dir/configs/peer-1-zephyr.toml"
install -m 0644 "$work_dir/configs/peer-3-linux.toml" "$artifact_dir/configs/peer-3-linux.toml"
install -m 0755 "$work_dir/zephyr/zephyr.elf" "$artifact_dir/zephyr/zephyr.elf"
install -m 0644 "$work_dir/zephyr/zephyr.bin" "$artifact_dir/zephyr/zephyr.bin"
install -m 0644 "$work_dir/zephyr/zephyr-runtime.dtb" "$artifact_dir/zephyr/zephyr-runtime.dtb"
install -m 0644 "$work_dir/starry/initramfs-aarch64.cpio.gz" "$artifact_dir/initramfs-starry-aarch64.cpio.gz"
install -m 0644 "$work_dir/linux/initramfs-aarch64.cpio.gz" "$artifact_dir/initramfs-linux-aarch64.cpio.gz"
install -m 0644 "$work_dir/linux-module/ivshmem.ko" "$artifact_dir/ivshmem.ko"
install -m 0644 "$work_dir/prepare-manifest.txt" "$artifact_dir/prepare-manifest.txt"

echo "prepared four-guest ivshmem-mix assets in $artifact_dir"
