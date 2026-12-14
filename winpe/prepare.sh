#!/usr/bin/env bash
# Build a standalone EFI loader from unmodified wimboot sources and pack local WinPE files.
set -euo pipefail
profile=$(cd "$(dirname "$0")" && pwd)
cd "$profile/.."
assets="$PWD/tmp/winpe"
export TGOS_OVMF_DIR="${TGOS_OVMF_DIR:-$assets/ovmf}"
pe=${1:-"$assets/pe-vga"}
source_tree=${2:-"$assets/wimsrc"}
revision=e5875648bd52a3b915ae54933d9adf8ac763baca # wimboot v2.9.0
files=(BCD boot.sdi bootmgfw.efi boot.wim)
for file in "${files[@]}"; do
    [[ -s "$pe/$file" ]] || { echo "Missing WinPE file $pe/$file" >&2; exit 1; }
done
mkdir -p "$assets"
if [[ ! -e "$source_tree" ]]; then
    git clone --depth 1 --branch v2.9.0 https://github.com/ipxe/wimboot.git "$source_tree"
fi
build=$(mktemp -d "$assets/build.XXXXXXXX")
trap 'rm -r -- "$build"' EXIT
git -C "$source_tree" archive "$revision" | tar -x -C "$build"
(cd "$build" && patch -s -p1 < "$profile/wimboot.patch")
cp "$profile/vga-gop.h" "$build/src/"
make -C "$build/src" -j4 wimboot.x86_64.unsigned
(cd "$pe" && printf '%s\n' "${files[@]}" | cpio -o -H newc) >"$build/winpe-vga.cpio"
cargo xtask ovmf --arch x86_64 | python3 -c '
import json, shutil, sys
firmware = json.load(sys.stdin)
for key in ("vars", "code"):
    with open(firmware[key], "rb") as stream:
        shutil.copyfileobj(stream, sys.stdout.buffer)
' >"$build/OVMF.fd"
[[ $(stat -c %s "$build/OVMF.fd") -eq 4194304 ]]
mv "$build/src/wimboot.x86_64.unsigned" "$assets/wimboot-vga.efi"
mv "$build/winpe-vga.cpio" "$build/OVMF.fd" "$assets/"
