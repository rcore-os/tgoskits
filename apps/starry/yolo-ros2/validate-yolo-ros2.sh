#!/bin/sh
# StarryOS acceptance test for the ROS2 YOLO pipeline (M4 end-to-end).
#
# Three separate processes of the same static binary:
#   detector (camera -> inference)  ->  monitor (detections)
# with a source process publishing the frame, so every stage crosses a real
# process and a real DDS hop -- intra-process delivery would not prove anything.
#
# The criterion is a literal diff against the baseline produced by yolo-detect
# (DET lines from the same model + frame on the host), not a tolerance: if the
# topic path changed the answer by one pixel, cmp fails.
#
# Every wait is event-driven (each node prints *_READY once its entities exist),
# because a fixed sleep is a latent false negative: one measured round loaded the
# model in 108.8 s instead of 3.4 s (whole-guest slowdown, same binary), and the
# fixed 10 s + 8 s stagger published the frame before the subscription existed.
#
# Tunables (all optional):
#   YOLO_ROS2_READY_TIMEOUT  seconds to wait for DETECTOR_READY (default 600)
#   YOLO_ROS2_WINDOW         seconds to wait for the detector to finish (default 400)
#   YOLO_ROS2_SOURCE_FRAMES  frames the source pushes (default 3; the first two
#                            absorb the discovery window, the detector stops after one)
#   YOLO_ROS2_SOURCE_PERIOD  source period in ms (default 4000)
set -u

NODE=${YOLO_NODE_BIN:-/usr/bin/yolo_node}
DATA=${YOLO_DATA:-/usr/share/yolo}
PARAM=$DATA/yolo11n_320.ncnn.param
BINM=$DATA/yolo11n_320.ncnn.bin
FRAME=$DATA/bus.ppm
EXPECT=$DATA/expected_det.txt
READY_TIMEOUT=${YOLO_ROS2_READY_TIMEOUT:-600}
WINDOW=${YOLO_ROS2_WINDOW:-400}
SRC_FRAMES=${YOLO_ROS2_SOURCE_FRAMES:-3}
SRC_PERIOD=${YOLO_ROS2_SOURCE_PERIOD:-4000}

DLOG=/tmp/ros2yolo_detector.log
SLOG=/tmp/ros2yolo_source.log
MLOG=/tmp/ros2yolo_monitor.log
GTXT=/tmp/ros2yolo_guest_det.txt

# The unicast template is the single source of truth for discovery config.
. "${ROS2_UC_LIB:-/usr/bin/ros2-unicast.sh}"

fail=0
bad() {
    echo "FAIL: $1"
    fail=1
}

# wait_log <logfile> <pattern> <limit_seconds>
wait_log() {
    _f=$1
    _p=$2
    _lim=$3
    _n=0
    while [ "$_n" -lt "$_lim" ]; do
        if grep -q "$_p" "$_f" 2>/dev/null; then
            echo "WAIT $_p after ${_n}s"
            return 0
        fi
        sleep 2
        _n=$((_n + 2))
    done
    echo "WAIT $_p TIMEOUT after ${_lim}s"
    return 1
}

echo "===== yolo-ros2 on StarryOS ====="
echo "node:  $(ls -l "$NODE" 2>/dev/null | awk '{print $5}')B"
echo "frame: $(ls -l "$FRAME" 2>/dev/null | awk '{print $5}')B  model: $(ls -l "$BINM" 2>/dev/null | awk '{print $5}')B"
echo "source_frames=$SRC_FRAMES period=${SRC_PERIOD}ms ready_timeout=${READY_TIMEOUT}s window=${WINDOW}s"

: > "$DLOG"
: > "$SLOG"
: > "$MLOG"

# Subscriber first, publisher last, and wait for the *_READY lines instead of
# trusting a fixed delay.
eval "$(ros2_unicast_env 0)"
$NODE --role detector --param "$PARAM" --bin "$BINM" --frames 1 --depth 1 \
    > "$DLOG" 2>&1 &
DPID=$!
wait_log "$DLOG" DETECTOR_READY "$READY_TIMEOUT" || bad "detector never became ready"

eval "$(ros2_unicast_env 1)"
$NODE --role monitor --frames 1 --depth 1 > "$MLOG" 2>&1 &
MPID=$!
wait_log "$MLOG" MONITOR_READY 300 || bad "monitor never became ready"

# Two SPDP intervals (5 s each) so both subscriptions are matched before the
# first frame exists.
sleep 10

eval "$(ros2_unicast_env 2)"
$NODE --role source --image "$FRAME" --frames "$SRC_FRAMES" --period-ms "$SRC_PERIOD" \
    --depth 1 > "$SLOG" 2>&1 &
SPID=$!
wait_log "$SLOG" SOURCE_READY 120 || bad "source never became ready"

waited=0
while [ "$waited" -lt "$WINDOW" ]; do
    if ! kill -0 "$DPID" 2>/dev/null; then
        break
    fi
    sleep 3
    waited=$((waited + 3))
done
sleep 3
for p in "$DPID" "$MPID" "$SPID"; do
    kill -TERM "$p" 2>/dev/null
done
sleep 1
for p in "$DPID" "$MPID" "$SPID"; do
    kill -KILL "$p" 2>/dev/null
done

echo "===== source ====="
cat "$SLOG"
echo "===== detector ====="
cat "$DLOG"
echo "===== monitor ====="
cat "$MLOG"

pub=$(grep -c '^SOURCE_PUB' "$SLOG" 2>/dev/null || true)
rx=$(grep -c '^DETECTOR_RX' "$DLOG" 2>/dev/null || true)
det=$(grep -c '^DET ' "$DLOG" 2>/dev/null || true)
bus=$(grep -c '^DET cls=5 ' "$DLOG" 2>/dev/null || true)
rf=$(grep -c '^RESULT_FRAME' "$MLOG" 2>/dev/null || true)
res=$(grep -c '^RESULT ' "$MLOG" 2>/dev/null || true)

echo "===== checks ====="
echo "CHECK source_pub=${pub:-0} (expect >=1)"
echo "CHECK detector_rx=${rx:-0} (expect >=1)"
echo "CHECK det_count=${det:-0} (expect 5)"
echo "CHECK bus_count=${bus:-0} (expect 1)"
echo "CHECK monitor_frames=${rf:-0} (expect >=1)"
echo "CHECK monitor_dets=${res:-0} (expect 5)"

[ "${pub:-0}" -ge 1 ] || bad "source never published a frame"
[ "${rx:-0}" -ge 1 ] || bad "detector never received the camera frame"
[ "${det:-0}" -eq 5 ] || bad "expected 5 detections, got ${det:-0}"
[ "${bus:-0}" -eq 1 ] || bad "expected exactly one class-5 (bus) detection"
[ "${rf:-0}" -ge 1 ] || bad "monitor never received a DetectionArray"
[ "${res:-0}" -eq 5 ] || bad "monitor expected 5 detections, got ${res:-0}"

# Byte-level equality with the yolo-detect baseline (host x86 / qemu-riscv64 /
# StarryOS all produce the same five lines).
grep '^DET ' "$DLOG" > "$GTXT" 2>/dev/null || true
if [ -f "$EXPECT" ]; then
    if cmp -s "$GTXT" "$EXPECT"; then
        echo "CHECK det_matches_baseline=yes"
    else
        bad "detection lines differ from the yolo-detect baseline"
        echo "--- expected ---"
        cat "$EXPECT"
        echo "--- got ---"
        cat "$GTXT"
    fi
else
    echo "CHECK det_matches_baseline=skipped (no $EXPECT)"
fi

echo "===== links ====="
grep '^YOLO_TIMING' "$DLOG" 2>/dev/null || true
grep '^RESULT_FRAME' "$MLOG" 2>/dev/null || true

if [ "$fail" -eq 0 ]; then
    echo "YOLO_ROS2_TEST_PASSED"
else
    echo "YOLO_ROS2_TEST_FAILED"
fi
exit 0
