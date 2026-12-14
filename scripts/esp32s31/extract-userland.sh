#!/usr/bin/env bash
# Extract the dynamic BusyBox and musl libc from the vendor squashfs.
#
# Usage: extract-userland.sh <flash-dump-or-squashfs> [offset] [output-dir]
#   offset defaults to 0x710000 (the rootfs partition in this repository's
#   partition table); pass 0 for a standalone rootfs.squashfs.
set -euo pipefail

SOURCE="${1:?usage: extract-userland.sh <flash-image> [offset] [output-dir]}"
OFFSET="${2:-0x710000}"
OUT="${3:-out/userland}"

command -v unsquashfs >/dev/null || { echo "unsquashfs not found" >&2; exit 1; }
offset=$((OFFSET))
mkdir -p "$OUT"
unsquashfs -quiet -o "$offset" -d "$OUT" "$SOURCE" \
    bin/busybox lib/libc.so
echo "userland: $OUT"
ls -l "$OUT/bin/busybox" "$OUT/lib/libc.so"
