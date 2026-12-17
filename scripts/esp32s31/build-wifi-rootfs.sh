#!/usr/bin/env bash
# Build the static RV32 WiFi runtime configuration tool and an EXTRA rootfs
# overlay for make-ext2-rootfs.sh.
#
# Usage: build-wifi-rootfs.sh <userland-dir> <work-dir> [output-rootfs]
# The overlay (work-dir/extra) contains bin/wifi_setup.  The existing rootfs
# init script and startup marker are preserved.
set -euo pipefail

USERLAND="${1:?usage: build-wifi-rootfs.sh <userland-dir> <work-dir> [output-rootfs]}"
WORK="${2:?usage: build-wifi-rootfs.sh <userland-dir> <work-dir> [output-rootfs]}"
OUT="${3:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"

mkdir -p "$WORK/extra/bin"
clang --target=riscv32-unknown-elf -march=rv32imac -mabi=ilp32 -O2 \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-pic -nostdlib \
    -static -fuse-ld=lld -mno-relax -Wl,--no-relax \
    -Wl,-T,"$HERE/wifi_linker.ld" -Wl,--build-id=none \
    -o "$WORK/extra/bin/wifi_setup" "$REPO/tools/esp32s31-wifi/wifi_setup.c"
chmod 755 "$WORK/extra/bin/wifi_setup"

if [ -n "$OUT" ]; then
    "$HERE/make-ext2-rootfs.sh" "$USERLAND" "$OUT" 0x200000 "$WORK/extra"
fi
