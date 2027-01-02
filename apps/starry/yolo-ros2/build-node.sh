#!/usr/bin/env bash
# Rebuild the yolo-ros2 node binary (riscv64-linux-musl, fully static) from the
# sources in this directory.
#
# Prerequisites (none of them are vendored into tgoskits):
#   * Zig 0.15.x                      -> ZIG (default: zig on PATH)
#   * a ZigROS checkout at zig-robotics/zigros@37a16f2 (or compatible)
#                                     -> ZIGROS_ROOT (default: ~/zigros)
#   * ncnn static libs for riscv64, built as described in yolo-detect/README.md
#                                     -> NCNN_SRC   (default: ~/ncnn-build/ncnn-master/src)
#                                     -> NCNN_BUILD (default: ~/ncnn-build/build-riscv64/src,
#                                        the directory holding libncnn.a and
#                                        the generated layer_registry.h)
#
# The script stages this app inside <ZIGROS_ROOT>/examples/ (temporary
# directory, removed on exit) so build.zig.zon can resolve the "zigros"
# dependency with a path relative to a proper ZigROS checkout, then strips the
# result. Same command line the committed binary was built with:
#   zig build -Dtarget=riscv64-linux-musl -Doptimize=ReleaseFast
#
# Usage: ./build-node.sh [output-path]        (default: ./node)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ZIG="${ZIG:-zig}"
ZIGROS_ROOT="${ZIGROS_ROOT:-$HOME/zigros}"
NCNN_SRC="${NCNN_SRC:-$HOME/ncnn-build/ncnn-master/src}"
NCNN_BUILD="${NCNN_BUILD:-$HOME/ncnn-build/build-riscv64/src}"
OUT="${1:-$HERE/node}"

[ -d "$ZIGROS_ROOT" ]   || { echo "error: ZIGROS_ROOT not found: $ZIGROS_ROOT" >&2; exit 1; }
[ -d "$ZIGROS_ROOT/examples" ] || { echo "error: $ZIGROS_ROOT does not look like the zigros repo" >&2; exit 1; }
[ -f "$NCNN_SRC/net.h" ] || { echo "error: NCNN_SRC has no net.h: $NCNN_SRC" >&2; exit 1; }
[ -f "$NCNN_BUILD/libncnn.a" ] || { echo "error: NCNN_BUILD has no libncnn.a: $NCNN_BUILD" >&2; exit 1; }

stage="$(mktemp -d "$ZIGROS_ROOT/examples/.yolo_node_repo.XXXXXX")"
trap 'rm -rf "$stage"' EXIT

cp "$HERE/build.zig" "$HERE/build.zig.zon" "$stage/"
cp -r "$HERE/src" "$HERE/msg" "$stage/"

(
    cd "$stage"
    "$ZIG" build \
        -Dtarget=riscv64-linux-musl \
        -Doptimize=ReleaseFast \
        -Dncnn-src="$NCNN_SRC" \
        -Dncnn-build="$NCNN_BUILD"
)

riscv64-linux-gnu-strip -o "$OUT" "$stage/zig-out/bin/yolo_node"
echo "built $(ls -l "$OUT" | awk '{print $5}')B -> $OUT"
readelf -d "$OUT" | grep -q '(NEEDED)' && { echo "error: $OUT is not static" >&2; exit 1; } || true
