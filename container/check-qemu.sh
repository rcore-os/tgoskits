#!/usr/bin/env bash
# The image owns both the installation receipt and the reviewed firmware.
set -euo pipefail

receipt=$(dirname "$(realpath "$0")")
version=$(<"$receipt/qemu.version")
case "$version" in
    11.1.1|11.1.2) ;;
    *) echo "unreviewed QEMU version: $version" >&2; exit 1 ;;
esac
prefix="/opt/qemu-$version"
for arch in aarch64 riscv64; do
    tool="qemu-system-$arch"
    selected=$(command -v "$tool" || true)
    if [[ "$selected" != "$prefix/bin/$tool" || -L "$selected" ]]; then
        echo "expected $prefix/bin/$tool, found ${selected:-nothing}" >&2
        exit 1
    fi
done

cd "$prefix"
# Compare both records: sha256sum -c alone accepts a missing line.
sha256sum bin/qemu-system-aarch64 bin/qemu-system-riscv64 | cmp - "$receipt/qemu.sha256" || {
    echo 'QEMU executables do not match the installation receipt' >&2
    exit 1
}
echo '894e2aef99590fc07ec6c60ab00282b8bc5d5d5bb2a1d0c6ada0c52df24274c0  share/qemu/opensbi-riscv64-generic-fw_dynamic.bin' | sha256sum -c -
for arch in aarch64 riscv64; do
    "$prefix/bin/qemu-system-$arch" --version | grep -Fx "QEMU emulator version $version"
done
