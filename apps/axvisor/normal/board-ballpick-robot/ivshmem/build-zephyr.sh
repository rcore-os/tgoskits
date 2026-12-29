#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

if [[ $# == 0 ]]; then
    echo "Usage: $0 <new-output-directory> [CMake options...]" >&2
    exit 2
fi

case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
workspace=$(git -C "$case_dir" rev-parse --show-toplevel)
module="$workspace/apps/zephyr/ivshmem"
output=$1
shift
if [[ -e "$output" || -L "$output" ]]; then
    echo "Output already exists: $output" >&2
    exit 2
fi

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
# Preserve the benchmark's relative includes in the private patch tree.
benchmark=tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark
staged="$stage/$benchmark"
mkdir -p "$staged" "$stage/apps/zephyr/ivshmem/samples"
cp -a -- "$module/samples/common" "$stage/apps/zephyr/ivshmem/samples/"
cp -a -- "$workspace/$benchmark/"{zephyr,roundtrip.h} "$staged/"
patch --batch --forward -d "$staged/zephyr" -p1 < "$case_dir/zephyr-manual-start.patch"

IVSHMEM_BENCH_ITERATIONS=100 IVSHMEM_BENCH_PREPARED=1 \
    cmake -S "$staged/zephyr" -B "$stage/build" -G Ninja \
    -DBOARD=orangepi_5_plus_rk3588 -DZEPHYR_EXTRA_MODULES="$module" "$@"
cmake --build "$stage/build"

mkdir -p "$stage/output"
install -m 0644 "$stage/build/zephyr/zephyr.bin" "$stage/output/zephyr.bin"
dtc -q -I dts -O dtb -o "$stage/output/zephyr.dtb" "$stage/build/zephyr/zephyr.dts"
dtb="$stage/output/zephyr.dtb"
# The firmware uses the compile-time ECAM layout. AxVisor inserts its own
# PCI host into the runtime DTB.
for node in /serial@9000000 /pci@b000000 /soc/pci@b000000 /pcie@b000000 /soc/pcie@b000000; do
    if fdtget -p "$dtb" "$node" >/dev/null 2>&1; then
        fdtput -r "$dtb" "$node"
    fi
done
for property in $(fdtget -p "$dtb" /chosen); do
    case "$property" in
        zephyr,*) fdtput -d "$dtb" /chosen "$property" ;;
    esac
done
mv -T -- "$stage/output" "$output"
