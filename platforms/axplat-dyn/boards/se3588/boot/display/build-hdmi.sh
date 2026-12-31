#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$(mktemp -d "${TMPDIR:-/tmp}/se3588-hdmi.XXXXXXXX")
cd "${1:?Pass the configured vendor U-Boot build directory}"
# The helper calls private driver APIs. Reject any other firmware ABI.
echo "9414105d9c764bcdf070471a8ac5179bb9e75f875c1f093c2f28686d42d105d6  u-boot" | sha256sum -c -
cc=aarch64-linux-gnu-gcc
"$cc" -nostdinc -isystem "$("$cc" -print-file-name=include)" \
    -Iinclude -Iarch/arm/include -include include/linux/kconfig.h \
    -D__KERNEL__ -D__UBOOT__ -Wall -Werror -fno-builtin -ffreestanding \
    -fshort-wchar -Os -fno-stack-protector -D__ARM__ -fno-pic -fno-pie \
    -mstrict-align -ffixed-r9 -ffixed-x18 -march=armv8-a+nosimd \
    -D__LINUX_ARM_ARCH__=8 -Iarch/arm/mach-rockchip/include -Idrivers/video/drm \
    -c -o "$out/hdmi.o" "$here/hdmi.c"
aarch64-linux-gnu-nm u-boot > "$out/map"
cd "$out"
aarch64-linux-gnu-nm -u hdmi.o | while read -r _ symbol; do
    addr=$(awk -v sym="$symbol" '$3==sym && $2 ~ /^[tT]$/ {print $1}' map)
    [[ $addr =~ ^[0-9a-f]+$ ]] || exit 1
    echo "$symbol = $((0x$addr + 0xeda11000));"
done > hdmi.ld
cat >> hdmi.ld <<'SCRIPT'
SECTIONS {
    . = 0xc000000;
    .text : { *(.text.entry) *(.text*) }
    .rodata : { *(.rodata*) }
    .data : { *(.data*) }
    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note*) }
}
SCRIPT
aarch64-linux-gnu-ld -T hdmi.ld -e hdmi_start -o hdmi.elf hdmi.o
aarch64-linux-gnu-objcopy -O binary hdmi.elf hdmi.bin
echo "$out/hdmi.bin"
