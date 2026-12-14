#!/usr/bin/env bash
set -euo pipefail
app=$(cd "$(dirname "$0")" && pwd)
cd "$app/../../.."
unset NESTED_CODEX NESTED_HANDOFF
for option in "$@"; do
    case "$option" in
        --codex) export NESTED_CODEX=1 ;;
        --kexec) export NESTED_HANDOFF=1 ;;
        *) echo "usage: $0 [--codex] [--kexec]" >&2; exit 2 ;;
    esac
done
export AXBUILD_NO_SNAPSHOT=1
export NESTED_ASSETS
NESTED_ASSETS=$(mktemp -d)
trap 'rm -rf -- "$NESTED_ASSETS"' EXIT
if [[ ${NESTED_HANDOFF:-} == 1 ]]; then
    : "${NESTED_KERNEL:?set the kexec-enabled cold kernel}"
    NESTED_KEXEC_TREE=$(realpath -e "${NESTED_KEXEC_TREE:?set the matching kexec checkout}")
    export NESTED_KEXEC_TREE
elif [[ -z ${NESTED_KERNEL:-} ]]; then
    cargo xtask starry build --arch riscv64 --preset qemu-riscv64 --smp 1
    NESTED_KERNEL=${CARGO_TARGET_DIR:-target}/riscv64gc-unknown-none-elf/release/starryos.bin
fi
cp "$NESTED_KERNEL" "$NESTED_ASSETS/inner.bin"
mkdir -p "$NESTED_ASSETS/initrd/tmp"
riscv64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror "$app/init.c" -o "$NESTED_ASSETS/initrd/init"
id=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
printf '%s' "$id" > "$NESTED_ASSETS/boot-id"
echo "NESTED_EXPECTED_BOOT=$id"
sha256sum "$NESTED_ASSETS/inner.bin"
if [[ ${NESTED_HANDOFF:-} == 1 ]]; then
    bash "$app/kexec/prepare.sh"
else
    cp "$NESTED_ASSETS/boot-id" "$NESTED_ASSETS/initrd/"
    cargo xtask image pack-initramfs "$NESTED_ASSETS/initrd" "$NESTED_ASSETS/init.cpio"
    sha256sum "$NESTED_ASSETS/init.cpio"
fi
if [[ ${NESTED_CODEX:-} == 1 ]]; then
    python3 -B "$app/codex.py"
else
    cargo xtask starry app qemu -t nested-qemu --arch x86_64
fi
