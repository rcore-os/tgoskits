#!/bin/sh
# Build a self-contained ARM64 tool bundle on the development machine.
set -eu
out=${1:?usage: build-tools.sh /path/to/tools.tar.gz}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

(
    cd "$tmp"
    curl -fLSs --retry 3 -o pciutils.tar.xz \
        https://cdn.kernel.org/pub/software/utils/pciutils/pciutils-3.13.0.tar.xz
    curl -fLSs --retry 3 -o pcimem.c \
        https://raw.githubusercontent.com/billfarrow/pcimem/09724edb1783a98da2b7ae53c5aaa87493aabc9b/pcimem.c
    sha256sum -c - <<'SUMS'
77f11f78298502634d1af50308f15a5788629f6cf45cba376f5009aea4cb4926  pciutils.tar.xz
4aa69453534a7a77a9b0074c64a8adb5a8df1c6de682535184c3ab2dac78fce0  pcimem.c
SUMS
    tar -xf pciutils.tar.xz
    make -C pciutils-3.13.0 CROSS_COMPILE=aarch64-linux-gnu- HOST=aarch64-linux \
        ZLIB=no DNS=no HWDB=no SHARED=no LDFLAGS=-static lspci setpci
    mkdir bin
    cp pciutils-3.13.0/lspci pciutils-3.13.0/setpci bin/
    aarch64-linux-gnu-strip bin/lspci bin/setpci
    aarch64-linux-gnu-gcc -static -s pcimem.c -o bin/pcimem
)
tar -czf "$out" -C "$tmp" bin/lspci bin/setpci bin/pcimem
sha256sum "$out"
