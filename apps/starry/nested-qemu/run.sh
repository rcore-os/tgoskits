#!/usr/bin/env bash
set -euo pipefail
app=$(cd "$(dirname "$0")" && pwd)
cd "$app/../../.."

usage() {
    echo "usage: $0 [--inner-arch riscv64|x86_64|aarch64|loongarch64] [--codex]"
    echo "       $0 --compare-x86_64 linux|starry [ALPINE_IMG]"
    echo "       $0 --kvm QEMU_BUNDLE FREERTOS_TAR_GZ BUSYBOX_IMG_TAR_XZ"
}

if [[ ${1:-} == --kvm ]]; then
    [[ $# == 4 ]] || { usage >&2; exit 2; }
    shift
    exec bash "$app/kvm/run.sh" "$app/kvm/check.c" "$@"
fi

inner_arch=riscv64
compare=
init_flags=()
if [[ ${1:-} == --compare-x86_64 ]]; then
    case "${2:-}:$#" in
        linux:2) ;;
        starry:3) rootfs=$(realpath -e "$3") ;;
        *) usage >&2; exit 2 ;;
    esac
    if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
        echo "comparison requires read/write access to /dev/kvm" >&2
        exit 1
    fi
    if [[ $2 == starry ]] && ! grep -qw vmx /proc/cpuinfo; then
        echo "nested comparison requires Intel VMX" >&2
        exit 1
    fi
    init_flags=(-DNESTED_COMPARE)
    compare=$2
    inner_arch=x86_64
    set --
fi
unset NESTED_CODEX
while [[ $# -gt 0 ]]; do
    case "$1" in
        --inner-arch)
            case "${2:-}" in
                riscv64|x86_64|aarch64|loongarch64) inner_arch=$2 ;;
                *) usage >&2; exit 2 ;;
            esac
            shift 2
            ;;
        --codex) export NESTED_CODEX=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
if [[ $inner_arch != riscv64 && ${NESTED_CODEX:-} == 1 ]]; then
    echo "--codex requires a riscv64 inner guest" >&2
    exit 2
fi

export AXBUILD_NO_SNAPSHOT=1
export NESTED_ASSETS
NESTED_ASSETS=$(mktemp -d)
trap 'rm -rf -- "$NESTED_ASSETS"' EXIT
printf '%s\n' "$inner_arch" > "$NESTED_ASSETS/inner-arch"

if [[ -z ${NESTED_KERNEL:-} ]]; then
    case "$inner_arch" in
        riscv64)
            cargo xtask starry build --arch riscv64 --preset qemu-riscv64 --smp 1
            NESTED_KERNEL=${CARGO_TARGET_DIR:-target}/riscv64gc-unknown-none-elf/release/starry.bin
            ;;
        x86_64)
            # The outer x86_64 build also emits a binary named starry.
            inner_target_dir="${CARGO_TARGET_DIR:-target}/nested-qemu-inner"
            CARGO_TARGET_DIR="$inner_target_dir" cargo xtask starry build \
                --arch x86_64 --preset qemu-x86_64 --smp 1 -c "$app/inner-x86_64.toml"
            NESTED_KERNEL=$inner_target_dir/x86_64-unknown-none/release/starry
            ;;
        aarch64)
            cargo xtask starry build --arch aarch64 --preset qemu-aarch64 --smp 1
            NESTED_KERNEL=${CARGO_TARGET_DIR:-target}/aarch64-unknown-none-softfloat/release/starry.bin
            ;;
        loongarch64)
            cargo xtask starry build --arch loongarch64 --preset qemu-loongarch64 --smp 1
            NESTED_KERNEL=${CARGO_TARGET_DIR:-target}/loongarch64-unknown-none-softfloat/release/starry
            ;;
    esac
fi

id=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
printf '%s' "$id" > "$NESTED_ASSETS/boot-id"
echo "NESTED_EXPECTED_BOOT=$id"
mkdir -p "$NESTED_ASSETS/initrd/tmp"
"${inner_arch}-linux-musl-gcc" -static -O2 -Wall -Wextra -Werror "${init_flags[@]}" \
    "$app/init.c" -o "$NESTED_ASSETS/initrd/init"
cp "$NESTED_ASSETS/boot-id" "$NESTED_ASSETS/initrd/"

case "$inner_arch" in
    riscv64|aarch64)
        kernel="$NESTED_ASSETS/inner.bin"
        initramfs="$NESTED_ASSETS/init.cpio"
        cp "$NESTED_KERNEL" "$kernel"
        ;;
    x86_64|loongarch64)
        esp="$NESTED_ASSETS/esp/EFI/BOOT"
        mkdir -p "$esp"
        initramfs="$esp/initramfs.cpio"
        if [[ $inner_arch == x86_64 ]]; then
            kernel="$esp/BOOTX64.EFI"
            objcopy -O binary "$NESTED_KERNEL" "$kernel"
        else
            kernel="$esp/BOOTLOONGARCH64.EFI"
            if ! llvm_objcopy=$(command -v llvm-objcopy); then
                llvm_objcopy="$(rustc --print target-libdir)/../bin/llvm-objcopy"
                if [[ ! -x $llvm_objcopy ]]; then
                    echo "missing llvm-objcopy (install LLVM or Rust llvm-tools)" >&2
                    exit 1
                fi
            fi
            "$llvm_objcopy" --strip-all -O binary "$NESTED_KERNEL" "$kernel"
        fi
        if [[ -n $compare ]]; then
            # Allow self-built kernels with different serial numbering to pick the console.
            printf 'rdinit=/init -- %s\n' "$id" > "$esp/cmdline.txt"
        else
            printf 'console=ttyS0 rdinit=/init -- %s\n' "$id" > "$esp/cmdline.txt"
        fi

        firmware=$(cargo xtask ovmf --arch "$inner_arch")
        code=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["code"])' <<<"$firmware")
        vars=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["vars"])' <<<"$firmware")
        install -m644 "$code" "$NESTED_ASSETS/OVMF_CODE.fd"
        install -m644 "$vars" "$NESTED_ASSETS/OVMF_VARS.fd"
        sha256sum "$NESTED_ASSETS"/OVMF_{CODE,VARS}.fd "$esp/cmdline.txt"
        ;;
esac
cargo xtask image pack-initramfs "$NESTED_ASSETS/initrd" "$initramfs"
sha256sum "$kernel" "$initramfs"

if [[ -n $compare ]]; then
    bash "$app/kvm/compare.sh" "$compare" "${rootfs:-}"
elif [[ ${NESTED_CODEX:-} == 1 ]]; then
    python3 -B "$app/codex.py"
else
    qemu_config="$(realpath "$NESTED_ASSETS")/qemu-x86_64.toml"
    # The expected identity comes from this run, independent of the deployed files.
    python3 - "$app/qemu-x86_64.toml" "$qemu_config" "$inner_arch" "$id" <<'PY'
from pathlib import Path
import sys

source, destination, arch, boot_id = sys.argv[1:]
config = Path(source).read_text()
original = r"success_regex = ['(?m)^NESTED_BOOT_PASSED\s*$']"
if config.count(original) != 1:
    sys.exit("expected exactly one nested QEMU success expression")
# Match the line ending as well, so a partial read cannot accept a longer marker.
success = rf"success_regex = ['(?m)^NESTED_BOOT_PASSED arch={arch} boot={boot_id}\r?\n']"
Path(destination).write_text(config.replace(original, success))
PY
    cargo xtask starry app qemu -t nested-qemu --arch x86_64 --qemu-config "$qemu_config"
fi
