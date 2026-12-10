#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 || ! -f $1 || ! -s $1 ]]; then
    echo "Usage: $0 <riscv64 Linux Image with CONFIG_KEXEC_FILE=y>" >&2
    exit 2
fi
linux_image=$(realpath -- "$1")
case_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
cd -- "$(git rev-parse --show-toplevel)"
export AXBUILD_NO_SNAPSHOT=1
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}
if [[ -n ${XTASK_BIN:-} ]]; then
    xtask=("$XTASK_BIN")
else
    xtask=(cargo xtask)
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/linux" "$work/starry"

"${xtask[@]}" starry build --arch riscv64 --preset qemu-riscv64 --smp 1
cp -- "$CARGO_TARGET_DIR/riscv64gc-unknown-none-elf/release/starryos.bin" "$work/linux/starry.bin"
riscv64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror "$case_dir/linux-init.c" -o "$work/linux/init"
riscv64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror "$case_dir/starry-init.c" -o "$work/starry/init"
printf 'read from the second initramfs\n' > "$work/starry/handoff-token"
"${xtask[@]}" image pack-initramfs "$work/starry" "$work/linux/starry.cpio"
"${xtask[@]}" image pack-initramfs "$work/linux" "$work/linux.cpio"

# Linux is the only cold-boot image. A real hardware reset must end the run.
timeout 30s qemu-system-riscv64 \
    -machine virt -accel tcg -cpu rv64 -smp 1 -m 512M \
    -nodefaults -display none -monitor none -serial stdio -nic none -no-reboot \
    -kernel "$linux_image" -initrd "$work/linux.cpio" \
    -append 'earlycon console=ttyS0 rdinit=/init panic=1' 2>&1 | tee "$work/serial.log"

LC_ALL=C awk '
    { sub(/\r$/, "") }
    /^LINUX_KEXEC_LOADED$/ { if (phase != 0) bad = 1; phase = 1 }
    /^STARRY_LINUX_KEXEC_PASSED$/ { if (phase != 1) bad = 1; phase = 2 }
    /^(LINUX_KEXEC_FAILED|STARRY_LINUX_KEXEC_FAILED):/ { bad = 1 }
    END { exit (bad || phase != 2) }
' "$work/serial.log" || {
    echo 'Expected Linux load and then Starry PID 1 success in one QEMU run' >&2
    exit 1
}
