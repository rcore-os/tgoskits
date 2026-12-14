#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
assets="$PWD/tmp/server2022"
mkdir -p "$assets"
build=$(mktemp -d "$assets/loader.XXXXXXXX")
trap 'rm -r -- "$build"' EXIT
git -C tmp/winpe/wimsrc archive e5875648bd52a3b915ae54933d9adf8ac763baca | tar -x -C "$build"
cp winpe/vga-gop.h server2022/boot.h "$build/src/"
sed -i '/^#include "efiboot.h"/a #include "boot.h"
    /EFI_HANDLE vdisk = NULL;/d
    /EFI_HANDLE vpartition = NULL;/d
    /\/\* Extract files from file system \*\//,/efi_boot ( vpartition );/c\	boot_system_disk();' "$build/src/efimain.c"
make -C "$build/src" -j4 wimboot.x86_64.unsigned
mv "$build/src/wimboot.x86_64.unsigned" "$assets/server.efi"
