#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

if [[ $# != 3 || -e $3 || -L $3 ]]; then
    echo "Usage: $0 <upstream-benchmark-assets> <interactive-zephyr-build> <new-output-directory>" >&2
    exit 2
fi

source_dir=$(realpath "$1")
zephyr_dir=$(realpath "$2")
output_dir=$3
case_dir=$(cd -- "$(dirname -- "$0")" && pwd)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
boot="$stage/output/emmc"
guest="$stage/output/ubuntu/guest-tests/ivshmem"
mkdir -p -- "$stage/input" "$boot/linux" "$boot/zephyr" "$guest"

gzip -dc -- "$source_dir/linux/initramfs.cpio.gz" |
    (cd "$stage/input" && cpio --quiet -id --no-absolute-filenames)
install -m 0644 "$stage/input/lib/modules/ivshmem.ko" "$guest/ivshmem.ko"
install -m 0755 "$stage/input/usr/bin/ivshmem-linux-bench" "$guest/ivshmem-linux-bench"
install -m 0755 "$case_dir/run.sh" "$guest/run.sh"
install -m 0644 "$source_dir/linux/Image" "$boot/linux/Image"
install -m 0644 "$zephyr_dir"/{zephyr.bin,zephyr.dtb} "$boot/zephyr/"
(
    cd "$stage/output"
    sha256sum emmc/linux/Image emmc/zephyr/{zephyr.bin,zephyr.dtb} ubuntu/guest-tests/ivshmem/* > SHA256SUMS
)
mv -T -- "$stage/output" "$output_dir"
