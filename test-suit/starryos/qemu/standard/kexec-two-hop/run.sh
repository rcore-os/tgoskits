#!/bin/sh
set -eu

case "${1-}" in
    aarch64) target=aarch64-unknown-none-softfloat ;;
    riscv64) target=riscv64gc-unknown-none-elf ;;
    *) echo "Usage: sh $0 <aarch64|riscv64>" >&2; exit 2 ;;
esac
[ "$#" -eq 1 ] || { echo "Expected exactly one architecture" >&2; exit 2; }
arch=$1
case_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
cd "$case_dir/../../../../.."

# CMake installs these files; the case cache also hashes them. Reserve this
# directory exclusively before any build so concurrent invocations fail closed.
fixture=$case_dir/c/fixture
mkdir "$fixture"
tmp=
cleanup() {
    if [ "${KEEP_FIXTURE:-0}" != 1 ]; then
        rm -f -- "$fixture/first.elf" "$fixture/second.elf" "$fixture/first.cpio" "$fixture/.target"
        rmdir -- "$fixture"
    fi
    if [ -n "$tmp" ]; then
        rm -f -- "$tmp/config.toml" "$tmp/build.log"
        rmdir -- "$tmp"
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
tmp=$(mktemp -d)

standard="$case_dir/../build-$target.toml"
prepare_target() {
    stage=$1
    level=$2
    # The build log level is embedded in the ELF and printed by the kernel
    # before reading boot arguments. Never infer build identity from bootargs.
    sed "s/^log = \"Warn\"\$/log = \"$level\"/" "$standard" > "$tmp/config.toml"
    grep -Fxq "log = \"$level\"" "$tmp/config.toml"
    if ! cargo xtask starry build --arch "$arch" --config "$tmp/config.toml" > "$tmp/build.log"; then
        cat "$tmp/build.log" >&2
        return 1
    fi
    cat "$tmp/build.log"
    elf=$(sed -n 's/^\[axbuild\] starry artifact elf=//p' "$tmp/build.log")
    if [ ! -s "$elf" ]; then
        echo "No unique ELF reported by the $stage target build" >&2
        return 1
    fi
    # Copy the explicitly reported result before the next Cargo invocation.
    cp -- "$elf" "$fixture/$stage.elf"
}

export AXBUILD_NO_SNAPSHOT=1

# Neither target may contain a built-in initramfs; the receiving kernel must
# acquire the first archive solely from the kexec_file_load handoff.
unset AX_BUILTIN_INITRAMFS
prepare_target first Info
prepare_target second Debug
if cmp -s "$fixture/first.elf" "$fixture/second.elf"; then
    echo "Expected two distinct target artifacts" >&2
    exit 1
fi

# Generate reproducible newc bytes without touching the source or guest disk.
# /boot/config is migrated from the memory root onto NVMe by the normal boot
# resource migration path. This archive intentionally contains no early init.
python3 - "$fixture/first.cpio" <<'PY'
import sys

with open(sys.argv[1], 'wb') as archive:
    for ino, (name, mode, data) in enumerate([
        (b'boot\0', 0o40755, b''),
        (b'boot/config\0', 0o100444, b'starry kexec first-hop archive\n'),
        (b'TRAILER!!!\0', 0, b''),
    ], 1):
        fields = (ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name), 0)
        archive.write(b'070701' + ''.join(f'{field:08x}' for field in fields).encode() + name)
        archive.write(b'\0' * (-archive.tell() % 4))
        archive.write(data)
        archive.write(b'\0' * (-archive.tell() % 4))
PY
chmod a-w "$fixture/first.elf" "$fixture/second.elf" "$fixture/first.cpio"
# Stamp the build identity so the case cannot silently consume fixtures built
# for another architecture from a previous KEEP_FIXTURE run.
printf '%s\n' "$target" > "$fixture/.target"

cargo xtask starry test qemu --arch "$arch" -c kexec-two-hop
