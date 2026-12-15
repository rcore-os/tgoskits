#!/usr/bin/env bash
# Build the boot assets used by the FML13V03 StarryOS boot test.
#
# Produces:
#   target/axbuild/fml13v03-starry/initramfs.cpio.gz
#   target/axbuild/fml13v03-starry/fml13v03.dtb
#
# The initramfs is a busybox memory root, because the board's NVMe and eMMC
# controllers have no StarryOS driver yet. Busybox and the musl loader come
# from the managed Alpine rootfs used by the StarryOS QEMU tests. Both assets
# are regenerated on every run: the board and U-Boot runners append kernel
# symbol maps to the configured initramfs in place.
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../../.." && pwd)
case_dir="$repo_root/test-suit/starryos/board/fml13v03/boot"
full_dtb="$repo_root/os/StarryOS/configs/board/fml13v03.dtb"
rootfs=${STARRY_ROOTFS:-"$repo_root/target/axbuild/rootfs/rootfs-riscv64-alpine.img"}
out_dir="$repo_root/target/axbuild/fml13v03-starry"
initramfs="$out_dir/initramfs.cpio.gz"
boot_dtb="$out_dir/fml13v03.dtb"

if [ ! -f "$rootfs" ]; then
    (cd "$repo_root" && cargo xtask starry rootfs --arch riscv64)
fi
if [ ! -f "$rootfs" ]; then
    echo "managed StarryOS riscv64 rootfs not found: $rootfs" >&2
    exit 1
fi
if [ ! -f "$full_dtb" ]; then
    echo "board device tree not found: $full_dtb" >&2
    exit 1
fi

mkdir -p "$out_dir"
work_dir=$(mktemp -d "$out_dir/assets.XXXXXX")
trap 'rm -rf "$work_dir"' EXIT

# The boot DTB is the complete board tree. Keeping every /memory and
# /reserved-memory node lets someboot derive its RAM map and reservations from
# firmware data instead of a trimmed copy. CPU-local storage is RAM-backed and
# needs no separate alias window on RISC-V.
cp -f "$full_dtb" "$boot_dtb"

root="$work_dir/root"
mkdir -p "$root"/{bin,dev,lib,proc,root,sys,tmp}

debugfs -R "dump /bin/busybox $root/bin/busybox" "$rootfs" >/dev/null 2>&1
debugfs -R "dump /lib/ld-musl-riscv64.so.1 $root/lib/ld-musl-riscv64.so.1" "$rootfs" >/dev/null 2>&1
chmod 755 "$root/bin/busybox" "$root/lib/ld-musl-riscv64.so.1"

install -m 755 "$case_dir/init" "$root/init"
for applet in sh mount echo cat ls ps sleep uname dmesg grep poweroff reboot mkdir; do
    ln -s busybox "$root/bin/$applet"
done

(cd "$root" && find . -print0 | cpio --null -o -H newc 2>/dev/null | gzip -9) > "$initramfs"
echo "initramfs: $initramfs"
sha256sum "$initramfs"
echo "dtb: $boot_dtb"
sha256sum "$boot_dtb"
