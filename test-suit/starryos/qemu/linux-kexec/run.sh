#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ! -f $2 || ! -s $2 ]]; then
    echo "Usage: $0 <aarch64|riscv64> <non-empty Linux Image with CONFIG_KEXEC_FILE=y>" >&2
    exit 2
fi
linux_image=$(realpath -- "$2")
case_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$case_dir/arch.sh" "$1"
cd -- "$(git -C "$case_dir" rev-parse --show-toplevel)"
export AXBUILD_NO_SNAPSHOT=1
if [[ -n ${XTASK_BIN:-} ]]; then
    xtask=("$XTASK_BIN")
else
    xtask=(cargo xtask)
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/linux" "$work/starry"

"${xtask[@]}" starry build --arch "$arch" --preset "qemu-$arch" --smp 1 | tee "$work/build.log"
elf=$(sed -n 's/^\[axbuild\] starry artifact elf=//p' "$work/build.log")
if [[ -z $elf || ! -s $elf.bin ]]; then
    echo "Missing Starry Image for $arch (reported ELF: '$elf')" >&2
    exit 1
fi
cp -- "$elf.bin" "$work/linux/starry.bin"
cc=("${cross_compile}gcc" -static -O2 -Wall -Wextra -Werror)
"${cc[@]}" -DCONSOLE="\"$console\"" "$case_dir/linux-init.c" -o "$work/linux/init"
"${cc[@]}" "$case_dir/starry-init.c" -o "$work/starry/init"
printf 'read from the second initramfs\n' > "$work/starry/handoff-token"
"${xtask[@]}" image pack-initramfs "$work/starry" "$work/linux/starry.cpio"
"${xtask[@]}" image pack-initramfs "$work/linux" "$work/linux.cpio"

# Linux is the only cold-boot image. A real hardware reset must end the run.
timeout 30s "qemu-system-$arch" "${qemu_args[@]}" -smp 1 -m 512M \
    -display none -monitor none -serial stdio -nic none -no-reboot \
    -kernel "$linux_image" -initrd "$work/linux.cpio" \
    -append "earlycon console=$console rdinit=/init panic=1" 2>&1 | tee "$work/serial.log" || {
    status=$?
    echo "$arch QEMU or serial capture failed (status $status)" >&2
    exit "$status"
}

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
