#!/bin/sh
set -eu

export PATH="/usr/local/bin:/opt/rust-toolchain/bin:/usr/sbin:/usr/bin:/bin:/sbin"
if [ -f /etc/profile.d/starry-kvm-sdk.sh ]; then
    . /etc/profile.d/starry-kvm-sdk.sh
fi

SRC_DIR="/root/workspace"
OUT_TARGET_DIR="${CARGO_TARGET_DIR:-/opt/starry-target}"
PERSIST_DIR="/opt/starry-selfbuilt"
JOBS="${CARGO_BUILD_JOBS:-4}"
LOG_LEVEL="${AX_LOG:-warn}"
SMP_CAP="${SMP:-16}"
LTO_MODE="${STARRY_INNER_LTO:-off}"
DEBUGINFO_LEVEL="0"
ONLINE_MODE=0

while [ $# -gt 0 ]; do
    case "$1" in
        --src)
            SRC_DIR="$2"
            shift 2
            ;;
        --target-dir)
            OUT_TARGET_DIR="$2"
            shift 2
            ;;
        --jobs|-j)
            JOBS="$2"
            shift 2
            ;;
        --lto)
            LTO_MODE="$2"
            shift 2
            ;;
        --fat-lto)
            LTO_MODE="fat"
            shift
            ;;
        --debuginfo)
            DEBUGINFO_LEVEL="2"
            shift
            ;;
        --online)
            ONLINE_MODE=1
            shift
            ;;
        -h|--help)
            cat <<EOF
Usage: build-inner-starry [--src DIR] [--target-dir DIR] [--jobs N] [--lto off|thin|fat] [--debuginfo] [--online]

Compiles the x86_64 StarryOS kernel directly inside StarryOS using the pre-staged
Rust nightly toolchain, persistent build cache (/opt/starry-target), single-CGU
low-memory release profile (peak RSS ~1.45 GiB), and persists the output kernel
binary to /opt/starry-selfbuilt/starryos.bin.
EOF
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 1
            ;;
    esac
done

[ -f "$SRC_DIR/Cargo.toml" ] || {
    echo "error: workspace Cargo.toml not found in $SRC_DIR (clone tgoskits into $SRC_DIR first)" >&2
    exit 1
}
[ -f "$SRC_DIR/scripts/targets/bare/x86_64-unknown-none.json" ] || {
    echo "error: bare target spec missing under $SRC_DIR/scripts/targets/bare/" >&2
    exit 1
}

mkdir -p "$OUT_TARGET_DIR"
cd "$SRC_DIR"

OFFLINE_FLAG="--offline"
if [ "$ONLINE_MODE" -eq 1 ]; then
    OFFLINE_FLAG=""
fi

case "$LTO_MODE" in
    off|thin|fat) ;;
    *)
        echo "error: invalid --lto '$LTO_MODE' (expected off, thin, or fat)" >&2
        exit 1
        ;;
esac

LTO_TOML="profile.release.lto=\"${LTO_MODE}\""
CGU_TOML='profile.release.codegen-units=1'
RUSTFLAGS_TOML="target.x86_64-unknown-none.rustflags=[\"--cfg\",\"chacha20_backend=\\\"soft\\\"\",\"-Zstack-protector=strong\",\"-Crelocation-model=pic\",\"-Clink-args=-pie\",\"-Clink-args=--gc-sections\",\"-Clink-args=-znorelro\",\"-Clink-args=-znostart-stop-gc\",\"-Clink-args=-Tlinker.x\",\"-Clink-args=-u _head\",\"-Cdebuginfo=${DEBUGINFO_LEVEL}\",\"-Cstrip=none\",\"-Cforce-frame-pointers=yes\"]"

t0="$(date +%s)"
echo "[build-inner-starry] Building x86_64 StarryOS from $SRC_DIR (target_dir=$OUT_TARGET_DIR, jobs=$JOBS, lto=$LTO_MODE, cgu=1)..."

AX_ARCH=x86_64 \
AX_EXCLUSIVE_CPU_POOL= \
AX_HOUSEKEEPING_CPUS= \
AX_LOG="$LOG_LEVEL" \
AX_NOHZ_FULL= \
AX_SCHEDULER_TICK_MS=10 \
AX_TARGET=x86_64-unknown-none \
AX_TASK_STACK_SIZE=262144 \
CARGO_UNSTABLE_JSON_TARGET_SPEC=true \
SMP="$SMP_CAP" \
cargo build \
    -p starryos \
    --target scripts/targets/bare/x86_64-unknown-none.json \
    -Z unstable-options \
    --target-dir "$OUT_TARGET_DIR" \
    --features ax-driver/nvme,ax-driver/virtio-gpu,ax-driver/virtio-input,ax-driver/virtio-net,ax-driver/virtio-socket,starry-kernel/kvm \
    -Z json-target-spec \
    -Z build-std=core,alloc \
    --config "$LTO_TOML" \
    --config "$CGU_TOML" \
    --config "$RUSTFLAGS_TOML" \
    --bin starryos \
    --release \
    --jobs "$JOBS" \
    $OFFLINE_FLAG

ELF_OUT="$OUT_TARGET_DIR/x86_64-unknown-none/release/starryos"
BIN_OUT="$OUT_TARGET_DIR/x86_64-unknown-none/release/starryos.bin"
[ -s "$ELF_OUT" ] || {
    echo "error: compiled ELF missing at $ELF_OUT" >&2
    exit 1
}
llvm-objcopy --strip-all -O binary "$ELF_OUT" "$BIN_OUT"
mkdir -p "$PERSIST_DIR"
cp "$ELF_OUT" "$PERSIST_DIR/starryos"
cp "$BIN_OUT" "$PERSIST_DIR/starryos.bin"
sync
t1="$(date +%s)"
elapsed=$((t1 - t0))
elf_bytes="$(wc -c < "$ELF_OUT" | tr -d ' ')"
bin_bytes="$(wc -c < "$BIN_OUT" | tr -d ' ')"

echo "[build-inner-starry] Done in ${elapsed}s"
echo "  ELF      : $ELF_OUT (${elf_bytes} bytes)"
echo "  BIN      : $BIN_OUT (${bin_bytes} bytes)"
echo "  Persisted: $PERSIST_DIR/starryos.bin"
echo "INNER_STARRY_BUILD_OK elapsed_s=${elapsed} bin=${PERSIST_DIR}/starryos.bin"
