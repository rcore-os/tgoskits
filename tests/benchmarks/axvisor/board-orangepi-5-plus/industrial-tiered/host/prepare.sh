#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Prepare the Orange Pi 5 Plus native-KVM host FIT payload and ostool configs.

set -eu
umask 022

usage() {
    printf 'Usage: %s HOST_IMAGE BUSYBOX ASSET_DIR OUT\n' "$0" >&2
    printf '  ASSET_DIR may be - to build a read-only host preflight image.\n' >&2
}

die() {
    printf 'prepare.sh: %s\n' "$*" >&2
    exit 1
}

[ "$#" -eq 4 ] || {
    usage
    exit 2
}

host_image=$1
busybox=$2
asset_dir=$3
out_dir=$4

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
init_src=$script_dir/init

[ -f "$host_image" ] && [ -r "$host_image" ] ||
    die "HOST_IMAGE is not a readable file: $host_image"
[ -f "$busybox" ] && [ -r "$busybox" ] ||
    die "BUSYBOX is not a readable file: $busybox"
[ -f "$init_src" ] && [ -r "$init_src" ] ||
    die "init script is missing: $init_src"

for required_tool in aarch64-linux-gnu-objcopy aarch64-linux-gnu-ld cpio gzip sed; do
    command -v "$required_tool" >/dev/null 2>&1 ||
        die "required command not found: $required_tool"
done

host_image_dir=$(CDPATH= cd -- "$(dirname -- "$host_image")" && pwd -P)
host_image_abs=$host_image_dir/$(basename -- "$host_image")
busybox_dir=$(CDPATH= cd -- "$(dirname -- "$busybox")" && pwd -P)
busybox_abs=$busybox_dir/$(basename -- "$busybox")

assets_enabled=0
if [ "$asset_dir" = "-" ]; then
    asset_dir=
else
    [ -d "$asset_dir" ] || die "ASSET_DIR is not a directory: $asset_dir"
    asset_dir=$(CDPATH= cd -- "$asset_dir" && pwd -P)
    for required_asset in \
        linux/Image \
        linux/initramfs.cpio.gz \
        zephyr/kvm/zephyr.elf \
        zephyr/axvisor/zephyr.bin \
        zephyr/axvisor/zephyr.dtb \
        run-kvm.sh \
        SHA256SUMS; do
        [ -f "$asset_dir/$required_asset" ] &&
            [ -r "$asset_dir/$required_asset" ] ||
            die "ASSET_DIR is missing required file: $required_asset"
    done
    assets_enabled=1
fi

mkdir -p -- "$out_dir"
out_dir=$(CDPATH= cd -- "$out_dir" && pwd -P)

staging=$(mktemp -d "$out_dir/.industrial-tiered-host.XXXXXX")
cleanup() {
    rm -rf -- "$staging"
}
trap cleanup 0
trap 'exit 130' INT
trap 'exit 143' TERM HUP

root=$staging/root
mkdir -p -- \
    "$root/bin" \
    "$root/dev" \
    "$root/proc" \
    "$root/sys" \
    "$root/tmp" \
    "$root/board" \
    "$root/guest"
chmod 1777 -- "$root/tmp"

cp -- "$init_src" "$root/init"
chmod 0755 -- "$root/init"
cp -- "$busybox_abs" "$root/bin/busybox"
chmod 0755 -- "$root/bin/busybox"

ln -s -- /board/usr/lib "$root/lib"
ln -s -- /board/usr/lib64 "$root/lib64"
ln -s -- /board/usr "$root/usr"

if [ "$assets_enabled" -eq 1 ]; then
    mkdir -p -- "$root/guest/industrial-tiered"
    cp -a -- "$asset_dir/." "$root/guest/industrial-tiered/"
    chmod 0755 -- "$root/guest/industrial-tiered/run-kvm.sh"
fi

(
    cd "$root"
    find . -print > "$staging/cpio.raw"
)
LC_ALL=C sort "$staging/cpio.raw" > "$staging/cpio.list"
(
    cd "$root"
    cpio --quiet -o -H newc < "$staging/cpio.list"
) > "$staging/host.cpio"
gzip -9 -c "$staging/host.cpio" > "$staging/host.cpio.gz"
rm -f -- "$staging/host.cpio" "$staging/cpio.raw" "$staging/cpio.list"

mkdir -p -- "$staging/host-build"
cp -- "$host_image_abs" "$staging/host-build/Image"
(
    cd "$staging/host-build"
    aarch64-linux-gnu-objcopy \
        -I binary \
        -O elf64-littleaarch64 \
        -B aarch64 \
        --rename-section .data=.text,alloc,load,readonly,code,contents \
        Image kernel.o
)
aarch64-linux-gnu-ld \
    -Ttext=0x2000000 \
    -e _binary_Image_start \
    "$staging/host-build/kernel.o" \
    -o "$staging/host"
chmod 0755 -- "$staging/host"

escape_toml_string() {
    printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

escape_shell_double_quoted() {
    printf '%s' "$1" | sed 's/[\\"$`]/\\&/g'
}

host_path=$out_dir/host
initramfs_path=$out_dir/host.cpio.gz
host_path_toml=$(escape_toml_string "$host_path")
initramfs_path_toml=$(escape_toml_string "$initramfs_path")
host_path_shell=$(escape_shell_double_quoted "$host_path")
build_cmd="test -s \"$host_path_shell\""
build_cmd_toml=$(escape_toml_string "$build_cmd")

{
    printf '%s\n' '[system.Custom]'
    printf 'build_cmd = "%s"\n' "$build_cmd_toml"
    printf 'elf_path = "%s"\n' "$host_path_toml"
    printf '%s\n' 'to_bin = false'
} > "$staging/host.toml"

{
    printf 'initramfs = "%s"\n' "$initramfs_path_toml"
    printf '%s\n' 'board_type = "OrangePi-5-Plus"'
    printf '%s\n' 'cmdline = "console=ttyS2,1500000 console=ttyFIQ0,1500000 earlycon=uart8250,mmio32,0xfeb50000 rdinit=/init loglevel=3 cpufreq.default_governor=performance"'
    printf '%s\n' 'timeout = 1200'
    printf '%s\n' 'fail_regex = ['
    printf '%s\n' '  "Kernel panic",'
    printf '%s\n' '  "Unable to mount root",'
    printf '%s\n' '  "(?m)^TIERED_HOST_FAIL\\b.*$",'
    printf '%s\n' '  "(?m)^TIERED_HOST_END rc=[1-9][0-9]*\\s*$",'
    printf '%s\n' ']'
    printf '%s\n' ''
    printf '%s\n' '[[shell_check_steps]]'
    printf '%s\n' 'shell_prefix = "TIERED_HOST_READY>"'
    printf '%s\n' 'shell_cmd = "start"'
    printf '%s\n' 'success_regex = ["(?m)^TIERED_HOST_END rc=0\\s*$"]'
} > "$staging/board.toml"

mv -f -- "$staging/host" "$out_dir/host"
mv -f -- "$staging/host.cpio.gz" "$out_dir/host.cpio.gz"
mv -f -- "$staging/host.toml" "$out_dir/host.toml"
mv -f -- "$staging/board.toml" "$out_dir/board.toml"

printf 'prepared host=%s\n' "$out_dir/host"
printf 'prepared initramfs=%s\n' "$out_dir/host.cpio.gz"
printf 'prepared host_config=%s\n' "$out_dir/host.toml"
printf 'prepared board_config=%s\n' "$out_dir/board.toml"
if [ "$assets_enabled" -eq 1 ]; then
    printf '%s\n' 'prepared mode=kvm-test'
else
    printf '%s\n' 'prepared mode=readonly-check'
fi
