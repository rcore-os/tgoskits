#!/bin/sh
# yolo-ros2 acceptance, multi-frame variant (W3 remaining item 1: throughput).
#
# Two cases in one guest boot, same three-process shape as validate-yolo-ros2.sh
# (source -> camera -> detector -> detections -> monitor):
#
#   multi    N frames published far enough apart that the detector is never
#            backlogged. Proves that "the pipeline answers every frame", not just
#            the first one, and that the answer still matches the yolo-detect
#            baseline byte for byte N times over.
#   backlog  the same N frames pushed back to back (period < one inference), so
#            the reliable queue has to absorb the difference. Records how many
#            frames actually arrived and requires the downstream counters to
#            stay consistent with what the detector published (no silent loss
#            between detector and monitor).
#
# The backlog case starts its source with --start-delay-ms: publishing the first
# 2.6 MB sample before the endpoints have matched sends the reliable writer into
# retransmission (measured publish 3.5 s instead of 0.3 s, and zero deliveries
# when the source finished before SEDP) -- apps/starry/ros2-yolo-notes/compat-issues.md 32. The delay is two SPDP
# intervals, not a fixed guess at inference speed.
#
# Latency / throughput are NOT judged here: the script only checks functional
# lines and prints the raw SOURCE_PUB / RESULT_FRAME stamps. Cross-process
# arithmetic on CLOCK_MONOTONIC belongs in the log analysis, not in a pass/fail
# line that would flap whenever the guest slows down (see compat-issues.md 31).
#
# Tunables (all optional):
#   YOLO_ROS2_READY_TIMEOUT  seconds to wait for *_READY (default 600)
#   YOLO_ROS2_MULTI_FRAMES   frames in the multi case (default 3)
#   YOLO_ROS2_MULTI_PERIOD   source period in ms for the multi case (default 20000;
#                            must stay above one inference pass on a loaded guest)
#   YOLO_ROS2_MULTI_DEPTH    QoS depth for the multi case (default 1)
#   YOLO_ROS2_MULTI_WINDOW   seconds to wait for the multi case to finish (default 600)
#   YOLO_ROS2_BACKLOG_FRAMES frames in the backlog case (default 3)
#   YOLO_ROS2_BACKLOG_PERIOD source period in ms for the backlog case (default 500)
#   YOLO_ROS2_BACKLOG        1 = run the backlog case, 0 = skip it (default 0).
#                            It is a probe, not an acceptance criterion: on
#                            StarryOS a burst of 2.6 MB samples (500 ms apart)
#                            stalls the pipeline for >10 min, so compat-issues.md 32 keeps it
#                            out of the pass/fail path until the cause is known.
#   YOLO_ROS2_BACKLOG_DELAY  source start delay in ms for the backlog case
#                            (default 12000 = two SPDP intervals, see compat-issues.md 32)
#   YOLO_ROS2_BACKLOG_WINDOW seconds to wait for the backlog case (default 600)
set -u

NODE=${YOLO_NODE_BIN:-/usr/bin/yolo_node}
DATA=${YOLO_DATA:-/usr/share/yolo}
PARAM=$DATA/yolo11n_320.ncnn.param
BINM=$DATA/yolo11n_320.ncnn.bin
FRAME=$DATA/bus.ppm
EXPECT=$DATA/expected_det.txt
READY_TIMEOUT=${YOLO_ROS2_READY_TIMEOUT:-600}

MF_FRAMES=${YOLO_ROS2_MULTI_FRAMES:-3}
MF_PERIOD=${YOLO_ROS2_MULTI_PERIOD:-20000}
MF_DEPTH=${YOLO_ROS2_MULTI_DEPTH:-1}
MF_WINDOW=${YOLO_ROS2_MULTI_WINDOW:-600}

BP_ENABLE=${YOLO_ROS2_BACKLOG:-0}
BP_FRAMES=${YOLO_ROS2_BACKLOG_FRAMES:-3}
BP_PERIOD=${YOLO_ROS2_BACKLOG_PERIOD:-500}
BP_DEPTH=${YOLO_ROS2_BACKLOG_DEPTH:-8}
BP_DELAY=${YOLO_ROS2_BACKLOG_DELAY:-12000}
BP_WINDOW=${YOLO_ROS2_BACKLOG_WINDOW:-600}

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

kill_all() {
    # 0 is used as a placeholder for "not started yet", but kill -TERM 0 signals
    # the caller's whole process group (it would kill this script and its
    # parent shell before any FAILED line is printed). Skip non-PIDs.
    for _p in "$@"; do
        [ "${_p:-0}" -gt 0 ] 2>/dev/null || continue
        kill -TERM "$_p" 2>/dev/null
    done
    sleep 1
    for _p in "$@"; do
        [ "${_p:-0}" -gt 0 ] 2>/dev/null || continue
        kill -KILL "$_p" 2>/dev/null
    done
}

# run_case <name> <frames> <period_ms> <depth> <window_s> <pid_base> <start_delay_ms>
# pid_base keeps the two cases on different ParticipantIndex values so a port
# left half-open by the first case cannot be mistaken for a discovery failure.
run_case() {
    _name=$1
    _frames=$2
    _period=$3
    _depth=$4
    _window=$5
    _base=$6
    _delay=$7

    _D=/tmp/mf_${_name}_det.log
    _S=/tmp/mf_${_name}_src.log
    _M=/tmp/mf_${_name}_mon.log
    _GET=/tmp/mf_${_name}_guest_det.txt
    _EXP=/tmp/mf_${_name}_expect.txt
    : > "$_D"
    : > "$_S"
    : > "$_M"

    echo "----- case $_name frames=$_frames period=${_period}ms depth=$_depth -----"

    eval "$(ros2_unicast_env "$_base")"
    $NODE --role detector --param "$PARAM" --bin "$BINM" --frames "$_frames" \
        --depth "$_depth" > "$_D" 2>&1 &
    _DPID=$!
    wait_log "$_D" DETECTOR_READY "$READY_TIMEOUT" || {
        bad "$_name: detector never became ready"
        kill_all "$_DPID" 0 0
        return 1
    }

    _m=$((_base + 1))
    eval "$(ros2_unicast_env "$_m")"
    $NODE --role monitor --frames "$_frames" --depth "$_depth" > "$_M" 2>&1 &
    _MPID=$!
    wait_log "$_M" MONITOR_READY 300 || {
        bad "$_name: monitor never became ready"
        kill_all "$_DPID" "$_MPID" 0
        return 1
    }

    # Two SPDP intervals (5 s each) so both subscriptions are matched before the
    # first frame exists.
    sleep 10

    _s=$((_base + 2))
    eval "$(ros2_unicast_env "$_s")"
    $NODE --role source --image "$FRAME" --frames "$_frames" --period-ms "$_period" \
        --start-delay-ms "$_delay" --depth "$_depth" > "$_S" 2>&1 &
    _SPID=$!
    wait_log "$_S" SOURCE_READY 120 || {
        bad "$_name: source never became ready"
        kill_all "$_DPID" "$_MPID" "$_SPID"
        return 1
    }

    # A publish can block (2.6 MB payload into a deeper queue hangs the source on
    # StarryOS, compat-issues.md 32). Without this guard the case would sit in the window loop
    # for the full timeout, which is indistinguishable from "slow inference".
    wait_log "$_S" SOURCE_PUB 180 || {
        bad "$_name: source never published, publish blocked"
        kill_all "$_DPID" "$_MPID" "$_SPID"
        return 1
    }

    _waited=0
    while [ "$_waited" -lt "$_window" ]; do
        if ! kill -0 "$_DPID" 2>/dev/null; then
            break
        fi
        sleep 3
        _waited=$((_waited + 3))
    done
    sleep 3
    kill_all "$_DPID" "$_MPID" "$_SPID"

    echo "===== $_name source ====="
    cat "$_S"
    echo "===== $_name detector ====="
    cat "$_D"
    echo "===== $_name monitor ====="
    cat "$_M"

    _pub=$(grep -c '^SOURCE_PUB' "$_S" 2>/dev/null || true)
    _rx=$(grep -c '^DETECTOR_RX' "$_D" 2>/dev/null || true)
    _det=$(grep -c '^DET ' "$_D" 2>/dev/null || true)
    _dpf=$(grep -c '^DETECTOR_PUB' "$_D" 2>/dev/null || true)
    _dp5=$(grep '^DETECTOR_PUB' "$_D" 2>/dev/null | grep -c 'dets=5' || true)
    _rf=$(grep -c '^RESULT_FRAME' "$_M" 2>/dev/null || true)
    _rf5=$(grep '^RESULT_FRAME' "$_M" 2>/dev/null | grep -c 'dets=5' || true)

    echo "===== $_name checks ====="
    echo "CHECK ${_name}_source_pub=${_pub:-0}"
    echo "CHECK ${_name}_detector_rx=${_rx:-0}"
    echo "CHECK ${_name}_det_lines=${_det:-0}"
    echo "CHECK ${_name}_detector_pub_frames=${_dpf:-0} all_dets5=${_dp5:-0}"
    echo "CHECK ${_name}_monitor_frames=${_rf:-0} all_dets5=${_rf5:-0}"
    echo "CHECK ${_name}_drops=$((_frames - ${_rx:-0}))"

    [ "${_pub:-0}" -ge 1 ] || bad "$_name: source never published a frame"
    [ "${_rx:-0}" -ge 1 ] || bad "$_name: detector never received a camera frame"
    # Every frame the detector took in must produce exactly one answer of 5 dets.
    [ "${_dpf:-0}" -eq "${_rx:-0}" ] || bad "$_name: detector answered ${_dpf:-0}/${_rx:-0} frames"
    [ "${_dp5:-0}" -eq "${_rx:-0}" ] || bad "$_name: some answer did not carry 5 detections"
    [ "${_det:-0}" -eq $((5 * ${_rx:-0})) ] || bad "$_name: ${_det:-0} DET lines for ${_rx:-0} frames"
    # Downstream must see exactly what the detector published.
    [ "${_rf:-0}" -eq "${_dpf:-0}" ] || bad "$_name: monitor saw ${_rf:-0}/${_dpf:-0} answers"
    [ "${_rf5:-0}" -eq "${_rf:-0}" ] || bad "$_name: some RESULT_FRAME did not carry 5 detections"

    # Byte-level equality with the yolo-detect baseline, once per answered frame.
    grep '^DET ' "$_D" > "$_GET" 2>/dev/null || true
    : > "$_EXP"
    _i=0
    while [ "$_i" -lt "${_rx:-0}" ]; do
        cat "$EXPECT" >> "$_EXP" 2>/dev/null || true
        _i=$((_i + 1))
    done
    if [ -f "$EXPECT" ] && [ "${_rx:-0}" -ge 1 ]; then
        if cmp -s "$_GET" "$_EXP"; then
            echo "CHECK ${_name}_det_matches_baseline=yes (${_rx} x $(wc -l < "$EXPECT") lines)"
        else
            bad "$_name: detection lines differ from the baseline"
            echo "--- expected ---"
            cat "$_EXP"
            echo "--- got ---"
            cat "$_GET"
        fi
    fi

    if [ "$_name" = "multi" ]; then
        [ "${_rx:-0}" -eq "$_frames" ] || bad "$_name: expected $_frames frames, got ${_rx:-0}"
    fi
    return 0
}

echo "===== yolo-ros2 multi-frame on StarryOS ====="
echo "node:  $(ls -l "$NODE" 2>/dev/null | awk '{print $5}')B"
echo "frame: $(ls -l "$FRAME" 2>/dev/null | awk '{print $5}')B  model: $(ls -l "$BINM" 2>/dev/null | awk '{print $5}')B"
echo "multi:   frames=$MF_FRAMES period=${MF_PERIOD}ms depth=$MF_DEPTH window=${MF_WINDOW}s"
echo "backlog: frames=$BP_FRAMES period=${BP_PERIOD}ms depth=$BP_DEPTH window=${BP_WINDOW}s"

run_case multi "$MF_FRAMES" "$MF_PERIOD" "$MF_DEPTH" "$MF_WINDOW" 0 0
if [ "$BP_ENABLE" = "1" ]; then
    run_case backlog "$BP_FRAMES" "$BP_PERIOD" "$BP_DEPTH" "$BP_WINDOW" 3 "$BP_DELAY"
else
    echo "backlog case skipped (YOLO_ROS2_BACKLOG=1 to run the burst probe, compat-issues.md 32)"
fi

echo "===== links ====="
grep '^SOURCE_PUB' /tmp/mf_multi_src.log 2>/dev/null || true
grep '^RESULT_FRAME' /tmp/mf_multi_mon.log 2>/dev/null || true
grep '^SOURCE_PUB' /tmp/mf_backlog_src.log 2>/dev/null || true
grep '^RESULT_FRAME' /tmp/mf_backlog_mon.log 2>/dev/null || true

if [ "$fail" -eq 0 ]; then
    echo "YOLO_ROS2_MULTI_TEST_PASSED"
else
    echo "YOLO_ROS2_MULTI_TEST_FAILED"
fi
exit 0
