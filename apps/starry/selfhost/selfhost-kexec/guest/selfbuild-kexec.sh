#!/bin/sh
# Guest-side kexec self-build loop: compile a StarryOS kernel with the guest
# toolchain, then hand the generated ELF to the kexec loader and switch to it.
# The verify program running as init prints SELFBUILD_KEXEC_OK.
set -eu

echo "SELFBUILD_KEXEC_START"

export PATH=/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin
export RUSTUP_HOME=/root/.rustup
export CARGO_HOME=/root/.cargo
export CARGO_BUILD_JOBS=1

arch_target="${SELFBUILD_TARGET:?SELFBUILD_TARGET is required}"
switch_cmdline="${SELFBUILD_CMDLINE:?SELFBUILD_CMDLINE is required}"

mount -t tmpfs -o size=12G tmpfs /tmp
export CARGO_TARGET_DIR=/tmp/build/target
mkdir -p "$CARGO_TARGET_DIR"

work=/tmp/tgoskits-selfbuild
rm -rf "$work"
mkdir -p "$work"
tar -xf /opt/tgoskits-src.tar -C "$work"
cd "$work"

echo "SELFBUILD_CARGO_BEGIN"
cargo build -p starryos --target "$arch_target" \
    --features ax-runtime/rtc,ax-driver/serial,ax-driver/nvme,ax-runtime/tls,kexec --offline
echo "SELFBUILD_CARGO_DONE"

binary="$CARGO_TARGET_DIR/$arch_target/debug/starryos"
if [ ! -s "$binary" ]; then
    echo "SELFBUILD_KEXEC_FAILED: missing $binary"
    exit 1
fi

cc -O2 -static -o /usr/bin/kexec-switch /usr/bin/kexec-switch.c
cc -O2 -static -o /usr/bin/kexec-selfbuild-verify /usr/bin/kexec-selfbuild-verify.c
echo "SELFBUILD_HELPERS_BUILT"

sync
exec /usr/bin/kexec-switch "$binary" "$switch_cmdline"
