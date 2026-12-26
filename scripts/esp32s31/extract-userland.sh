#!/usr/bin/env bash
# Extract the dynamic BusyBox and musl libc from the vendor squashfs.
#
# Usage: extract-userland.sh <flash-dump-or-squashfs> [offset] [output-dir]
#   offset defaults to the rootfs partition in partition-table.csv; pass 0
#   for a standalone rootfs.squashfs.
set -euo pipefail

SOURCE="${1:?usage: extract-userland.sh <flash-image> [offset] [output-dir]}"
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
OFFSET="${2:-$(python3 "$SCRIPT_DIR/layout.py" ROOTFS_OFFSET)}"
OUT="${3:-out/userland}"

command -v unsquashfs >/dev/null || { echo "unsquashfs not found" >&2; exit 1; }
offset=$((OFFSET))
[ -n "$OUT" ] && [ "$OUT" != "/" ] || { echo "refusing output directory: $OUT" >&2; exit 1; }
rm -rf -- "$OUT"
mkdir -p "$OUT"
unsquashfs -quiet -o "$offset" -d "$OUT" "$SOURCE" \
    bin/busybox lib/libc.so
echo "userland: $OUT"
ls -l "$OUT/bin/busybox" "$OUT/lib/libc.so"
