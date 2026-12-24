#!/usr/bin/env bash
set -euo pipefail

case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
workspace=$(git -C "$case_dir" rev-parse --show-toplevel)
build_dir="$workspace/target/ballpick-hard-real-time-preemption"

cmake -S "$case_dir" -B "$build_dir" -G Ninja \
  -DBOARD=orangepi_5_plus_rk3588 "$@"
cmake --build "$build_dir"

dtc -I dts -O dtb -o "$build_dir/zephyr/zephyr.dtb" \
  "$build_dir/zephyr/zephyr.dts"
for property in $(fdtget -p "$build_dir/zephyr/zephyr.dtb" /chosen); do
  case "$property" in
    zephyr,*) fdtput -d "$build_dir/zephyr/zephyr.dtb" /chosen "$property" ;;
  esac
done

echo "Built $build_dir/zephyr/zephyr.bin"
echo "Built $build_dir/zephyr/zephyr.dtb"
