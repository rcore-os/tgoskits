#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
profile=winpe
assets="$PWD/tmp/winpe"
export TGOS_OVMF_DIR="${TGOS_OVMF_DIR:-$assets/ovmf}"
for file in wimboot-vga.efi winpe-vga.cpio OVMF.fd; do
    [[ -s "$assets/$file" ]] || { echo "Missing $file. Run $profile/prepare.sh first." >&2; exit 1; }
done

config=$profile/qemu.toml
if [[ -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} ]]; then
    umask 077
    config=$(mktemp "$assets/qemu-XXXXXXXX.toml")
    trap 'unlink "$config"' EXIT
    sed 's|"-display", "gtk"|"-display", "none", "-vnc", "unix:${workspace}/tmp/winpe/vga.vnc", "-qmp", "unix:${workspace}/tmp/winpe/vga.sock,server=on,wait=off"|' "$profile/qemu.toml" >"$config"
    echo "VNC socket: $assets/vga.vnc"
fi
cargo xtask axvisor qemu --arch x86_64 -c "$profile/build.toml" --qemu-config "$config"
