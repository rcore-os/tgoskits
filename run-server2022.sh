#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
assets="$PWD/tmp/server2022"
export TGOS_OVMF_DIR="${TGOS_OVMF_DIR:-$PWD/tmp/winpe/ovmf}"
[[ -s "$assets/system.raw" ]] || { echo "Missing $assets/system.raw" >&2; exit 1; }
mode=server
case "${1:-}" in
    --winpe) mode=setup ;;
    "") [[ -s "$assets/server.efi" ]] || ./server2022/prepare.sh ;;
    *) echo "Usage: $0 [--winpe]" >&2; exit 2 ;;
esac
config=server2022/qemu.toml
if [[ -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} ]]; then
    umask 077
    config=$(mktemp "$assets/qemu-XXXXXXXX.toml")
    trap 'unlink "$config"' EXIT
    sed 's|"-display", "gtk"|"-display", "none", "-vnc", "unix:${workspace}/tmp/server2022/server.vnc", "-qmp", "unix:${workspace}/tmp/server2022/server.sock,server=on,wait=off"|' server2022/qemu.toml >"$config"
    echo "VNC socket: $assets/server.vnc"
fi
cargo xtask axvisor qemu --arch x86_64 -c "server2022/build-$mode.toml" --qemu-config "$config"
