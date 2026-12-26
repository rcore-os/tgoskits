#!/usr/bin/env bash
# Stage the ZigROS rclcpp node (riscv64-linux-musl, fully static) plus the
# cross-process validation script into the StarryOS rootfs overlay.
#
# The node binary is the same source as ros2-minimal but rebuilt with
# `--role talker|listener|service` support, so one binary can be started three
# times as three independent processes.
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:?STARRY_OVERLAY_DIR is required}"

if [[ "${STARRY_ARCH:-}" != riscv64 ]]; then
    echo "error: ros2-crossproc requires riscv64, got ${STARRY_ARCH:-<unset>}" >&2
    exit 1
fi

node_bin="${ROS2_NODE_BIN:-$app_dir/node}"
if [[ ! -f "$node_bin" ]]; then
    echo "error: rclcpp node binary not found at $node_bin" >&2
    exit 1
fi

if readelf -d "$node_bin" 2>/dev/null | grep -q '(NEEDED)'; then
    echo "error: $node_bin is not fully static (dynamic section present)" >&2
    exit 1
fi

install -Dm0755 "$node_bin" "$overlay_dir/usr/bin/node"
install -Dm0755 "$app_dir/validate-crossproc.sh" "$overlay_dir/usr/bin/validate-crossproc.sh"
install -Dm0755 "$app_dir/ros2-unicast.sh" "$overlay_dir/usr/bin/ros2-unicast.sh"
install -Dm0755 "$app_dir/netprobe" "$overlay_dir/usr/bin/netprobe"
