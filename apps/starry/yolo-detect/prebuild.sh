#!/usr/bin/env bash
# Stage the ncnn-based YOLO11n detector, its model files and a fixed test frame
# into the StarryOS rootfs overlay.
#
# The binary is riscv64-linux-musl, statically linked against ncnn + libc, so
# the overlay carries no shared-object closure and no private loader (contrast
# with the sg2002 voice app, which ships its own glibc). Static-ness is asserted
# here because a dynamic build would fail on target with a much less obvious
# error than this check.
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:?STARRY_OVERLAY_DIR is required}"

if [[ "${STARRY_ARCH:-}" != riscv64 ]]; then
    echo "error: yolo-detect requires riscv64, got ${STARRY_ARCH:-<unset>}" >&2
    exit 1
fi

yolo_bin="${YOLO_BIN:-$app_dir/yolo}"
if [[ ! -f "$yolo_bin" ]]; then
    echo "error: yolo binary not found at $yolo_bin" >&2
    exit 1
fi

if readelf -d "$yolo_bin" 2>/dev/null | grep -q '(NEEDED)'; then
    echo "error: $yolo_bin is not fully static (dynamic section present)" >&2
    exit 1
fi

install -Dm0755 "$yolo_bin" "$overlay_dir/usr/bin/yolo"
install -Dm0755 "$app_dir/validate-yolo.sh" "$overlay_dir/usr/bin/validate-yolo.sh"

install -Dm0644 "$app_dir/data/yolo11n_320.ncnn.param" "$overlay_dir/usr/share/yolo/yolo11n_320.ncnn.param"
install -Dm0644 "$app_dir/data/yolo11n_320.ncnn.bin"   "$overlay_dir/usr/share/yolo/yolo11n_320.ncnn.bin"
install -Dm0644 "$app_dir/data/bus.ppm"                "$overlay_dir/usr/share/yolo/bus.ppm"
