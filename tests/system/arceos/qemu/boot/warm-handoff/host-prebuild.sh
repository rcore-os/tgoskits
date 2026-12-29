#!/bin/sh
# Build the independent hot-boot target before the loader kernel is compiled.
set -eu

case "$(basename "$AXBUILD_CASE_DIR")" in
    warm-handoff) ;;
    *) exit 0 ;;
esac
case "$AXBUILD_ARCH" in
    aarch64 | riscv64) ;;
    *) exit 0 ;;
esac

workspace=$(cd "$AXBUILD_CASE_DIR/../../../../../.." && pwd)
artifact="$AXBUILD_CASE_DIR/warm-target-$AXBUILD_ARCH.elf"
log=$(mktemp)
trap 'rm -f "$log"' EXIT

(
    cd "$workspace"
    cargo xtask arceos build \
        --package arceos-warm-target \
        --arch "$AXBUILD_ARCH" \
        --config apps/arceos/warm_target/build.toml
) >"$log" 2>&1 || {
    cat "$log" >&2
    exit 1
}

elf=$(sed -n 's/.*\[axbuild\] cargo build elf=//p' "$log" | tail -n 1)
if [ -z "$elf" ] || [ ! -f "$elf" ]; then
    cat "$log" >&2
    echo "warm target build did not report an ELF artifact" >&2
    exit 1
fi
cp "$elf" "$artifact"
printf 'warm target: %s\n' "$artifact"
