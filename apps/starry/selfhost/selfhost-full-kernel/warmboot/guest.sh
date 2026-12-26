#!/bin/sh
# PID 1 in an isolated test VM. The adapter owns the disposable source tree.
set -eu
[ "$$" = 1 ] && [ "$#" = 3 ] && [ "$(uname -m)" = x86_64 ] || exit 2
src=$1
build=$2
transfer=$3
assets=$(cd "$(dirname "$0")" && pwd)
id=$(cat "$assets/boot-id")
case "$id" in *[!0-9a-f]*) exit 2 ;; esac
[ "$(printf %s "$id" | wc -c)" -eq 32 ] || exit 2
[ -x "$build" ] && [ -x "$transfer" ] && [ -s "$assets/init.cpio" ] || exit 2

phase=setup
trap 'echo "SELFHOST_WARM_FAILED $phase"; exit 1' EXIT
work=$(mktemp -d)
entry="$src/os/StarryOS/starryos/src/main.rs"
output="$src/target/x86_64-unknown-none/release/starryos"
test ! -e "$output"
test "$(grep -Fxc 'extern "C" fn main() {' "$entry")" = 1
# Compile the identity into the kernel itself. A fresh command line alone
# would allow a stale kernel to boot a new initramfs and falsely pass.
sed -i '/^extern "C" fn main() {$/a\    ax_std::println!("SELFHOST_WARM_KERNEL '"$id"'");' "$entry"
phase=build
echo "SELFHOST_WARM_BUILD $id"
"$build" "$src"
phase=publish
sh "$assets/guest-selfbuild.sh" --publish-only "$src" "$work/kernel.elf"
cmp "$output" "$work/kernel.elf"
strings "$work/kernel.elf" | grep -Fq "SELFHOST_WARM_KERNEL $id"
echo "SELFHOST_WARM_PUBLISHED $id"
phase=transfer
# Retain ELF headers, the entry note and relocation symbols. A raw .bin
# or a fully stripped file cannot be used by the warm-image parser.
objcopy --strip-debug "$work/kernel.elf" "$work/warm.elf"
sync
echo "SELFHOST_WARM_TRANSFER $id"
exec "$transfer" "$work/warm.elf" "$assets/init.cpio" "$id"
