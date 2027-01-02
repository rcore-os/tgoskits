#!/usr/bin/env bash
# Stage the ROS2 YOLO pipeline into the StarryOS rootfs overlay.
#
# What goes in: the static node binary, the acceptance script, the shared
# unicast template, the ncnn model, one test frame and the exact detection
# baseline that the script diffs against.
#
# The model / frame are shared with yolo-detect instead of being copied into this
# app (8 MB of duplicates would have to be kept in sync by hand).
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:?STARRY_OVERLAY_DIR is required}"
sibling_dir="$(dirname "$app_dir")"

if [[ "${STARRY_ARCH:-}" != riscv64 ]]; then
    echo "error: yolo-ros2 requires riscv64, got ${STARRY_ARCH:-<unset>}" >&2
    exit 1
fi

node_bin="${YOLO_NODE_BIN:-$app_dir/node}"
if [[ ! -f "$node_bin" ]]; then
    echo "error: node binary not found at $node_bin" >&2
    exit 1
fi

# A dynamic build would fail on target far less obviously than this check does.
if readelf -d "$node_bin" 2>/dev/null | grep -q '(NEEDED)'; then
    echo "error: $node_bin is not fully static (dynamic section present)" >&2
    exit 1
fi

data_src="${YOLO_DATA_SRC:-$sibling_dir/yolo-detect/data}"
for f in yolo11n_320.ncnn.param yolo11n_320.ncnn.bin bus.ppm; do
    if [[ ! -f "$data_src/$f" ]]; then
        echo "error: missing $data_src/$f (set YOLO_DATA_SRC)" >&2
        exit 1
    fi
done

unicast_src="${ROS2_UC_LIB_SRC:-$sibling_dir/ros2-crossproc/ros2-unicast.sh}"
if [[ ! -f "$unicast_src" ]]; then
    echo "error: missing unicast template $unicast_src (set ROS2_UC_LIB_SRC)" >&2
    exit 1
fi

install -Dm0755 "$node_bin" "$overlay_dir/usr/bin/yolo_node"
install -Dm0755 "$app_dir/validate-yolo-ros2.sh" "$overlay_dir/usr/bin/validate-yolo-ros2.sh"
install -Dm0755 "$app_dir/validate-yolo-ros2-multi.sh" \
    "$overlay_dir/usr/bin/validate-yolo-ros2-multi.sh"
install -Dm0755 "$unicast_src" "$overlay_dir/usr/bin/ros2-unicast.sh"

install -Dm0644 "$data_src/yolo11n_320.ncnn.param" "$overlay_dir/usr/share/yolo/yolo11n_320.ncnn.param"
install -Dm0644 "$data_src/yolo11n_320.ncnn.bin"   "$overlay_dir/usr/share/yolo/yolo11n_320.ncnn.bin"
install -Dm0644 "$data_src/bus.ppm"                "$overlay_dir/usr/share/yolo/bus.ppm"
install -Dm0644 "$app_dir/data/expected_det.txt"   "$overlay_dir/usr/share/yolo/expected_det.txt"
