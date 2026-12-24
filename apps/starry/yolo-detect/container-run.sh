#!/bin/sh
# Container-side entry for the yolo-detect app (see apps/starry/ros2-yolo-notes/compat-issues.md 19/20).
# Same three environment facts as ros2-crossproc: CARGO_HOME is /opt/cargo,
# the image ships no crate registry, and rootfs archives are re-downloaded
# unless TGOS_IMAGE_DOWNLOAD_DIR points at a persistent mount.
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
exec cargo xtask starry app qemu -t yolo-detect --arch riscv64
