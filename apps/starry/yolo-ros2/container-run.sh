#!/bin/sh
# Container-side entry for the yolo-ros2 app.
#
# Same three environment facts as ros2-crossproc / yolo-detect (apps/starry/ros2-yolo-notes/compat-issues.md
# 19/20): CARGO_HOME is /opt/cargo, the image ships no crate registry, and the
# rootfs archive is re-downloaded unless TGOS_IMAGE_DOWNLOAD_DIR is mounted.
#
# It also exports the node binary path for prebuild.sh: the ZigROS build output
# lives on the host ($PWD of this script is /workspace, the mounted tgoskits).
set -e

CARGO_HOME_DIR="${CARGO_HOME:-/opt/cargo}"
mkdir -p "$CARGO_HOME_DIR"
printf '%s\n' \
    '[source.crates-io]' \
    'replace-with = "ustc"' \
    '' \
    '[source.ustc]' \
    'registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"' \
    > "$CARGO_HOME_DIR/config.toml"

export TGOS_IMAGE_DOWNLOAD_DIR=/tgosimages

git config --global --add safe.directory /workspace
exec cargo xtask starry app qemu -t yolo-ros2 --arch riscv64
