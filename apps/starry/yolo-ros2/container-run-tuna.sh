#!/bin/sh
# Same entry as container-run.sh, but with the crates mirror swapped from ustc to
# TUNA. The ustc sparse index started answering 429 (rate limited) on 2026-12-02,
# which turns a 2-minute build into half an hour of retries. TUNA and rsproxy
# both answer 200 in ~0.15 s from this host.
#
# Usage: docker run ... -v .../container-run-tuna.sh:/run-app.sh ... sh /run-app.sh
set -e

CARGO_HOME_DIR="${CARGO_HOME:-/opt/cargo}"
mkdir -p "$CARGO_HOME_DIR"
printf '%s\n' \
    '[source.crates-io]' \
    'replace-with = "tuna"' \
    '' \
    '[source.tuna]' \
    'registry = "sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/"' \
    > "$CARGO_HOME_DIR/config.toml"

export TGOS_IMAGE_DOWNLOAD_DIR=/tgosimages

git config --global --add safe.directory /workspace
exec cargo xtask starry app qemu -t yolo-ros2 --arch riscv64
