#!/usr/bin/env bash

set -euo pipefail

if [[ $# -ne 1 ]]; then
    printf 'Usage: %s <05_drivers_gpio_uart directory>\n' "$0" >&2
    exit 1
fi

chainloader_dir=$(cd -- "$(dirname -- "$0")" && pwd)
source_dir=$1

for board in rpi3 rpi4; do
    make -C "$source_dir" BSP="$board"
    cp -- "$source_dir/kernel8.img" "$chainloader_dir/demo_payload_$board.img"
done
