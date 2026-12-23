#!/bin/sh
set -eu

export PATH="/usr/local/bin:/opt/rust-toolchain/bin:/usr/sbin:/usr/bin:/bin:/sbin"

PINGS="${NET_BENCH_PINGS:-200}"
CONNS="${NET_BENCH_CONNS:-50}"
STREAM_MIB="${NET_BENCH_MIB:-16}"
PORT="${NET_BENCH_PORT:-19430}"
SKIP_L2=0
INNER_ACCEL="auto"

while [ $# -gt 0 ]; do
    case "$1" in
        --pings)
            PINGS="$2"
            shift 2
            ;;
        --conns)
            CONNS="$2"
            shift 2
            ;;
        --mib)
            STREAM_MIB="$2"
            shift 2
            ;;
        --l1-only)
            SKIP_L2=1
            shift
            ;;
        --accel)
            INNER_ACCEL="$2"
            shift 2
            ;;
        -h|--help)
            cat <<EOF
Usage: bench-inner-net [--pings N] [--conns N] [--mib M] [--accel auto|tcg|kvm] [--l1-only]

Runs the two-path Network I/O latency & throughput benchmark across:
  1. L1 (outer KVM StarryOS) loopback (127.0.0.1)
  2. L1 -> L0 (10.0.2.2:$PORT virtio-net-pci, if host server is running)
  3. L2 (inner StarryOS) loopback (127.0.0.1)
  4. L2 -> L1 (10.0.2.2:$PORT inner virtio-net-pci across VM boundary)
EOF
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 1
            ;;
    esac
done

command -v net-io-bench >/dev/null 2>&1 || {
    echo "error: /usr/local/bin/net-io-bench is not installed" >&2
    exit 1
}

echo "=== [1/3] L1 Outer StarryOS Loopback (127.0.0.1) ==="
net-io-bench --self-loopback --label l1-kvm-loopback --port 19431 --pings "$PINGS" --conns "$CONNS" --mib "$STREAM_MIB"

if net-io-bench --target 10.0.2.2 --label l1-to-l0-virtio-net --port "$PORT" --pings "$PINGS" --conns "$CONNS" --mib "$STREAM_MIB" 2>/dev/null; then
    echo "=== [2/3] L1 -> L0 Host VirtIO-Net (10.0.2.2:$PORT) Measured ==="
else
    echo "=== [2/3] L1 -> L0 Host server not running on 10.0.2.2:$PORT (skipped) ==="
fi

if [ "$SKIP_L2" -eq 1 ]; then
    echo "NET_IO_BENCH_SUITE_PASSED"
    exit 0
fi

echo "=== [3/3] Starting L1 Server (0.0.0.0:$PORT) & Benchmarking L2 Inner StarryOS ==="
net-io-bench --serve --bind 0.0.0.0 --port "$PORT" >/tmp/l1-net-bench-srv.log 2>&1 &
SRV_PID=$!
cleanup() {
    kill "$SRV_PID" 2>/dev/null || true
    wait "$SRV_PID" 2>/dev/null || true
}
trap cleanup EXIT INT TERM
sleep 1

L2_CMD="net-io-bench --self-loopback --label l2-inner-loopback --port 19431 --pings $PINGS --conns $CONNS --mib $STREAM_MIB && net-io-bench --target 10.0.2.2 --label l2-to-l1-virtio-net --port $PORT --pings $PINGS --conns $CONNS --mib $STREAM_MIB"
run-inner-starry --accel "$INNER_ACCEL" --agent-cmd "$L2_CMD"

echo "NET_IO_BENCH_SUITE_PASSED"
