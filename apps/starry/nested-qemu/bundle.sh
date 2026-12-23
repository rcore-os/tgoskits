#!/usr/bin/env bash
# Copy the selected QEMU, its loader and its own libraries into a private tree.
set -euo pipefail
if [[ $# != 2 || ($1 != riscv64 && $1 != x86_64) ]]; then
    echo "usage: $0 {riscv64|x86_64} DIRECTORY" >&2
    exit 2
fi
dst=$2
qemu=$(realpath "$(command -v "qemu-system-$1")")
mkdir -p "$dst/lib"
install -m755 "$qemu" "$dst/qemu-system-$1"
deps=$(ldd "$qemu")
if grep -q '=> not found' <<<"$deps"; then
    printf '%s\n' "$deps" >&2
    exit 1
fi
mapfile -t libs < <(awk '$2=="=>" && $3 ~ /^\// {print $3} $1 ~ /^\// {print $1}' <<<"$deps")
for lib in "${libs[@]}"; do
    install -m755 "$lib" "$dst/lib/"
done
test -x "$dst/lib/ld-linux-x86-64.so.2"
if [[ $1 == riscv64 ]]; then
    bios=$(dirname "$qemu")/../share/qemu/opensbi-riscv64-generic-fw_dynamic.bin
    install -m644 "$bios" "$dst/opensbi.bin"
else
    # Ubuntu 22.04 ships the TCG accelerator as a loadable module.
    module=$(find /usr/lib -name accel-tcg-x86_64.so -print -quit)
    firmware=$(find /usr/share -name kvmvapic.bin -print -quit)
    install -m755 "${module:?missing QEMU TCG module}" "$dst/"
    install -m644 "${firmware:?missing kvmvapic.bin}" "$dst/"
fi
