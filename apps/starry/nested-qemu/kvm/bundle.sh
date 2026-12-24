#!/usr/bin/env bash
# Prepare the x86 QEMU distribution used by both the demo and the benchmark.
set -euo pipefail
if [[ $# != 1 ]]; then
    echo "usage: $0 DIRECTORY" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
dst=$1
qemu=$(command -v qemu-system-x86_64)
qemu=$(realpath "$qemu")
# Ubuntu 22.04 ships the TCG accelerator as a loadable module.
module=$(find /usr/lib -name accel-tcg-x86_64.so -print -quit)
firmware=$(find /usr/share -name kvmvapic.bin -print -quit)
mkdir -p "$dst/lib"
install -m755 "$qemu" "$dst/qemu-system-x86_64"
bash "$here/../copy-libs.sh" "$qemu" "$dst/lib"
test -x "$dst/lib/ld-linux-x86-64.so.2"
install -m755 "${module:?missing QEMU TCG module}" "$dst/"
install -m644 "${firmware:?missing kvmvapic.bin}" "$dst/"
