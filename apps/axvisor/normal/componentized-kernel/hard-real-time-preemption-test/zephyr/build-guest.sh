#!/usr/bin/env bash
set -euo pipefail

case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
workspace=$(git -C "$case_dir" rev-parse --show-toplevel)
build_dir="$workspace/target/ballpick-hard-real-time-preemption"

cmake -S "$case_dir" -B "$build_dir" -G Ninja \
  -DBOARD=orangepi_5_plus_rk3588 "$@"
cmake --build "$build_dir"

echo "Built $build_dir/zephyr/zephyr.bin"
