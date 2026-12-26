#!/usr/bin/env bash
# Stage the ZigROS rclcpp node (riscv64-linux-musl, fully static) into the
# StarryOS rootfs overlay.
#
# Source binary: built with
#   ~/zigros/examples/example_node$ zig build -Dtarget=riscv64-linux-musl -Doptimize=ReleaseFast
# ReleaseFast (NDEBUG) is required, not ReleaseSafe: ReleaseSafe keeps the
# CycloneDDS q_thread.c:257 assert, which fires intermittently on riscv64
# (清单 10 in apps/starry/ros2-yolo-notes/compat-issues.md).
# `pub_sub_node.want_lto = false` in build.zig (LTO trips a target-abi
# module-flag conflict in ld.lld). The same file is archived in the project at
# 工作/输出/zigros/ros2_node_riscv64_static.
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:?STARRY_OVERLAY_DIR is required}"

if [[ "${STARRY_ARCH:-}" != riscv64 ]]; then
    echo "error: ros2-minimal requires riscv64, got ${STARRY_ARCH:-<unset>}" >&2
    exit 1
fi

node_bin="${ROS2_NODE_BIN:-$app_dir/node}"
if [[ ! -f "$node_bin" ]]; then
    echo "error: rclcpp node binary not found at $node_bin" >&2
    echo "       set ROS2_NODE_BIN to the zig-built example_node binary" >&2
    exit 1
fi

# A static musl ELF must have no PT_INTERP / dynamic section; verify before
# shipping it into the image so a dynamical build never slips through silently.
if readelf -d "$node_bin" 2>/dev/null | grep -q '(NEEDED)'; then
    echo "error: $node_bin is not fully static (dynamic section present)" >&2
    exit 1
fi

install -Dm0755 "$node_bin" "$overlay_dir/usr/bin/node"
install -Dm0755 "$app_dir/ros2-node.sh" "$overlay_dir/usr/bin/ros2-node.sh"
install -Dm0755 "$app_dir/validate.sh" "$overlay_dir/usr/bin/validate.sh"
