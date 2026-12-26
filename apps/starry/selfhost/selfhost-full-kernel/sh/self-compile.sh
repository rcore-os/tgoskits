#!/usr/bin/env bash
set -euo pipefail

echo "SELFHOST_START"
export PATH=/root/.cargo/bin:/usr/local/bin:$PATH
export RUSTUP_HOME=/root/.rustup
export CARGO_HOME=/root/.cargo

echo "RUSTC=$(rustc --version)"
echo "CARGO=$(cargo --version)"
echo "FREE_KB=$(df /opt | tail -1 | awk '{print $4}')"

echo "MOUNT_TEST_START"
mount -t tmpfs -o size=12G tmpfs /tmp
echo "TMPFS_MOUNTED"
df -h /tmp

export CARGO_TARGET_DIR=/tmp/build/target
export CARGO_BUILD_JOBS=1
mkdir -p "$CARGO_TARGET_DIR"

cd /opt/starry


echo "CARGO_BUILD_START"
cargo build -p axplat-dyn-starry --bin starry --target riscv64gc-unknown-none-elf --features graphics,ax-driver/nvme,ax-driver/virtio-net,ax-driver/virtio-gpu,ax-driver/virtio-input,ax-driver/virtio-socket --offline 2>&1
echo "CARGO_BUILD_PASSED"

BINARY=/tmp/build/target/riscv64gc-unknown-none-elf/debug/starry
if [ -f "$BINARY" ] && [ -s "$BINARY" ]; then
    echo "BINARY_EXISTS"
    ls -la "$BINARY"
    echo "SELFHOST_SUCCESS"
else
    echo "BINARY_MISSING"
    echo "SELFHOST_FAILED"
fi
