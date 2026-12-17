#!/usr/bin/env bash
set -euo pipefail

case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
workspace=$(git -C "$case_dir" rev-parse --show-toplevel)
build_dir="$workspace/target/ballpick-zephyr-task-switch"

cmake -S "$case_dir/guest" -B "$build_dir" -G Ninja \
  -DBOARD=orangepi_5_plus_rk3588 "$@"
cmake --build "$build_dir"

# AxVisor supplies the runtime PL011 through the VM configuration.
dtc -I dts -O dtb -o "$build_dir/zephyr/zephyr.dtb" "$build_dir/zephyr/zephyr.dts"
fdtput -d "$build_dir/zephyr/zephyr.dtb" /chosen zephyr,console zephyr,shell-uart
