#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
config=se3588-display
if [[ $# == 2 && $1 == --linkr ]]; then
    config=se3588-linkr
    ramdisk=$(realpath "$2")
    test -s "$ramdisk"
elif [[ $# == 2 && $1 == --ubuntu ]]; then
    config=ubuntu
    sdk=$(realpath "$2")
    test -d "$sdk"
    if [[ -n ${SE3588_MESA_ROOT:-} ]]; then
        SE3588_MESA_ROOT=$(realpath "$SE3588_MESA_ROOT")
        test -d "$SE3588_MESA_ROOT"
        export SE3588_MESA_ROOT
    fi
elif [[ $# != 0 ]]; then
    echo "usage: $0 [--linkr desktop.cpio.gz | --ubuntu SDK_BINARY]" >&2
    exit 2
fi
cd "$here/../../../../../.."
profile="$here/../$config.toml"
if [[ $config == ubuntu ]]; then
    app="$PWD/apps/starry/ubuntu-desktop/se3588"
    profile="$app/build.toml"
    if [[ ${SE3588_PERSISTENT:-0} == 1 ]]; then
        profile="$app/persistent.toml"
    fi
fi
cargo xtask starry build -c "$profile"
out=$(mktemp -d "${TMPDIR:-/tmp}/se3588-display.XXXXXXXX")
cp "${CARGO_TARGET_DIR:-target}"/aarch64-unknown-none-softfloat/release/starry.bin "$out/"
cp "$here/../se3588.dtb" "$out/se.dtb"
cp "$here/boot.its" "$out/"
cd "$out"
if [[ $config == se3588-linkr ]]; then
    cp "$ramdisk" ram.cpio
elif [[ $config == ubuntu ]]; then
    python3 "$app/prepare.py" "$sdk"
    # Keep firmware on the board. U-Boot fills this uncompressed slot in RAM.
    mkdir -p slot/lib/firmware
    truncate -s 274432 slot/lib/firmware/mali_csffw.bin
    (cd slot && find lib | cpio -o -H newc > ../ram.cpio)
    (cd root && find . | cpio -o -H newc | gzip -6 >> ../ram.cpio)
else
    mkdir -p root/{dev,proc,sys,tmp,root}
    aarch64-linux-gnu-gcc -static -Os -s -Wall -Wextra -Werror -o root/init "$here/init.c"
    (cd root && find . | cpio -o -H newc > ../ram.cpio)
fi
fdtput -t s se.dtb /chosen bootargs "earlycon=uart8250,mmio32,0xfeb50000 rdinit=/init"
mkimage -f boot.its screen.itb
sha256sum "$out/screen.itb"
