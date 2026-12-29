#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <AKA checkout> <build directory> [CMake options...]" >&2
    exit 2
fi

case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
workspace=$(git -C "$case_dir" rev-parse --show-toplevel)
module="$workspace/apps/zephyr/ivshmem"
app=$(cd -- "$1/zephyr/orangepi_robot_control" && pwd)
build=$2
shift 2
profile="$module/samples/common/boards/orangepi_5_plus_rk3588_axvisor.dtsi"

export AKA_ZEPHYR_APP="$app"
cmake -S "$app" -B "$build" -G Ninja -DBOARD=orangepi_5_plus_rk3588 \
    -DKCONFIG_ROOT="$case_dir/zephyr.Kconfig" \
    -DZEPHYR_EXTRA_MODULES="$module" "-DDTC_OVERLAY_FILE=$profile;$app/app.overlay" "$@"
cmake --build "$build"

dtb="$build/zephyr/robot-control.dtb"
dtc -q -I dts -O dtb -o "$dtb" "$build/zephyr/zephyr.dts"
# The firmware uses the compiled nodes. AxVisor supplies the runtime PCI
# window and the virtual console, while UART6 is a passed-through device.
fdtput -r "$dtb" /serial@9000000 /pci@b000000
for property in $(fdtget -p "$dtb" /chosen); do
    case "$property" in
        zephyr,*) fdtput -d "$dtb" /chosen "$property" ;;
    esac
done
