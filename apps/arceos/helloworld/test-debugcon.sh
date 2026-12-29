#!/usr/bin/env bash
# Run from the workspace root. Keep each capture separate, even on failure.
set -euo pipefail
mkdir -p target
dir=$(mktemp -d "$PWD/target/debugcon.XXXXXXXX")
echo "Capture directory: $dir"
args=()
case "${1:-}" in
    on) args+=(--config apps/arceos/helloworld/build-debugcon.toml)
        printf 'ArceOS debugcon\n' > "$dir/expected" ;;
    off) : > "$dir/expected" ;;
    *) echo "Usage: $0 on|off" >&2; exit 2 ;;
esac
cat > "$dir/qemu.toml" <<TOML
args = [
  "-machine", "q35", "-cpu", "max", "-m", "128M", "-smp", "1",
  "-nographic", "-serial", "mon:stdio",
  "-chardev", "file,id=debug,path=$dir/debug.bin",
  "-device", "isa-debugcon,iobase=0xe9,chardev=debug",
]
uefi = true
to_bin = true
fail_regex = ['(?i)\bpanic(?:ked)?\b']
timeout = 90

[[shell_check_steps]]
success_regex = ["Hello, world!"]
TOML
export TMPDIR="$dir"
cargo xtask arceos qemu --preset qemu-x86_64 -p arceos-helloworld \
    "${args[@]}" --qemu-config "$dir/qemu.toml" 2>&1 | tee "$dir/serial.log"
cmp "$dir/expected" "$dir/debug.bin"
if grep -Fq 'ArceOS debugcon' "$dir/serial.log"; then
    echo "Debug output leaked to the serial log" >&2
    exit 1
fi
