#!/bin/sh
set -eu

fixture_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$fixture_dir"

backend=${1:-lock-api-spin}
case "$backend" in
    lock-api-spin|lock-api-irqsave|native-provider) ;;
    *)
        printf 'unsupported RISC-V fixture backend: %s\n' "$backend" >&2
        exit 2
        ;;
esac

linker_script="$fixture_dir/linker-riscv64.ld"
extra_rustflags="-C link-arg=-T$linker_script -C link-arg=--gc-sections -C relocation-model=static"
target_dir=${CARGO_TARGET_DIR:-"$fixture_dir/target"}
case "$target_dir" in
    /*) ;;
    *) target_dir="$fixture_dir/$target_dir" ;;
esac
image="$target_dir/riscv64gc-unknown-none-elf/release/rsext4-lock-provider-fixture"

RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$extra_rustflags" \
    cargo build \
        --manifest-path "$fixture_dir/Cargo.toml" \
        --release \
        --target riscv64gc-unknown-none-elf \
        --no-default-features \
        --features "$backend"

log=$(mktemp)
trap 'rm -f "$log"' EXIT
set +e
timeout --foreground "${QEMU_TIMEOUT_SECONDS:-30}s" \
    "${QEMU_SYSTEM_RISCV64:-qemu-system-riscv64}" \
    -machine virt \
    -m 512M \
    -smp 1 \
    -nographic \
    -bios default \
    -kernel "$image" >"$log" 2>&1
status=$?
set -e
cat "$log"

if [ "$status" -ne 0 ]; then
    printf 'QEMU fixture failed or timed out (status %s)\n' "$status" >&2
    exit "$status"
fi
if ! grep -Fq 'RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED' "$log"; then
    printf 'QEMU exited without the ext4 mount/inode-read success marker\n' >&2
    exit 1
fi
