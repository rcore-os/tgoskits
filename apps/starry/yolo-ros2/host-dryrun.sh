#!/bin/bash
# Host-side dry run of the yolo-ros2 pipeline: three qemu-riscv64 processes of the
# same static node, same unicast config as on StarryOS.
#
# Why this exists: nine tenths of code-level problems (the EventsExecutor handle
# lifetime bug among them, 清单 30) reproduce here in ~90 s, while a StarryOS
# round costs a container build plus a QEMU boot. Run this first, then the app.
#
# Prereqs (see 项目进程 §2.6.1):
#   ~/zigros/examples/yolo_node/zig-out/bin/yolo_node   built static binary
#   ~/yolo-build/data/{yolo11n_320.ncnn.param,.bin,bus.ppm}
#   ./ros2-unicast.sh next to this script (or ROS2_UC_LIB pointing at it)
#
# Usage: bash host-dryrun.sh [frames] [period_ms] [depth] [start_delay_ms]
#   frames=3 period_ms=3000 depth=1         multi-frame, no backlog (default: 1 frame)
#   frames=3 period_ms=500  depth=1 12000   backlogged burst after the discovery
#                                           window (清单 32: publishing before the
#                                           endpoints match costs seconds per frame)
#
# Prints per-frame pub->result latency from the CLOCK_MONOTONIC stamps the node
# emits (SOURCE_PUB ts= / RESULT_FRAME ts=), the host-side reference for the
# same arithmetic on the guest.
set -u

FRAMES="${1:-1}"
PERIOD="${2:-3000}"
DEPTH="${3:-1}"
DELAY="${4:-0}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
NODE="${YOLO_NODE_BIN:-$HOME/zigros/examples/yolo_node/zig-out/bin/yolo_node}"
DATA="${YOLO_DATA_SRC:-$HOME/yolo-build/data}"
UC="${ROS2_UC_LIB:-$HERE/../ros2-crossproc/ros2-unicast.sh}"
RUNNER="${YOLO_RUNNER:-qemu-riscv64}"

[ -f "$NODE" ] || { echo "error: node not found: $NODE (set YOLO_NODE_BIN)"; exit 1; }
[ -f "$UC" ]   || { echo "error: unicast template not found: $UC (set ROS2_UC_LIB)"; exit 1; }
. "$UC"

: > /tmp/h_det.log
: > /tmp/h_src.log
: > /tmp/h_mon.log

eval "$(ros2_unicast_env 0)"
$RUNNER "$NODE" --role detector --param "$DATA/yolo11n_320.ncnn.param" \
  --bin "$DATA/yolo11n_320.ncnn.bin" --frames "$FRAMES" --depth "$DEPTH" > /tmp/h_det.log 2>&1 &
DPID=$!
sleep 10

eval "$(ros2_unicast_env 1)"
$RUNNER "$NODE" --role monitor --frames "$FRAMES" --depth "$DEPTH" > /tmp/h_mon.log 2>&1 &
MPID=$!
sleep 8

eval "$(ros2_unicast_env 2)"
$RUNNER "$NODE" --role source --image "$DATA/bus.ppm" --frames "$FRAMES" \
  --period-ms "$PERIOD" --start-delay-ms "$DELAY" --depth "$DEPTH" > /tmp/h_src.log 2>&1 &
SPID=$!

for _ in $(seq 1 30); do
  kill -0 "$DPID" 2>/dev/null || break
  sleep 3
done
sleep 3
kill -TERM "$DPID" "$MPID" "$SPID" 2>/dev/null
sleep 1
kill -KILL "$DPID" "$MPID" "$SPID" 2>/dev/null
wait 2>/dev/null

echo "=== SOURCE ==="; cat /tmp/h_src.log
echo "=== DETECTOR ==="; cat /tmp/h_det.log
echo "=== MONITOR ==="; cat /tmp/h_mon.log
echo "=== counts ==="
echo "pub=$(grep -c '^SOURCE_PUB' /tmp/h_src.log) rx=$(grep -c '^DETECTOR_RX' /tmp/h_det.log) det=$(grep -c '^DET ' /tmp/h_det.log) result_frames=$(grep -c '^RESULT_FRAME' /tmp/h_mon.log) result_dets=$(grep -c '^RESULT ' /tmp/h_mon.log)"

echo "=== latency (CLOCK_MONOTONIC stamps) ==="
if command -v python3 >/dev/null 2>&1; then
  python3 - /tmp/h_src.log /tmp/h_mon.log "$FRAMES" <<'PY'
import re, sys
src_log, mon_log, frames = sys.argv[1], sys.argv[2], int(sys.argv[3])
pub = {}
for line in open(src_log, errors="ignore"):
    m = re.match(r"SOURCE_PUB frame_id=(\d+).*ts=([\d.]+)", line)
    if m:
        pub[int(m.group(1))] = float(m.group(2))
res = {}
for line in open(mon_log, errors="ignore"):
    m = re.match(r"RESULT_FRAME frame_id=(\d+).*ts=([\d.]+)", line)
    if m:
        res[int(m.group(1))] = float(m.group(2))
if not res:
    print("no RESULT_FRAME stamps")
else:
    for fid in sorted(res):
        if fid in pub:
            print(f"frame {fid}: pub->result {(res[fid] - pub[fid]) / 1000:.2f} s")
    ts = sorted(res.values())
    if len(ts) > 1:
        span = (ts[-1] - ts[0]) / 1000.0
        print(f"throughput: {len(ts) / span:.3f} frame/s over {len(ts)} frames ({span:.2f} s)")
    print(f"frames: published={len(pub)} delivered={len(res)} requested={frames}")
PY
fi
