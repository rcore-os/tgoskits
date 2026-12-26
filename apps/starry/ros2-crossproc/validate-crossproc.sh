#!/bin/sh
# Cross-process ROS2 on StarryOS: separate processes of the same rclcpp binary
# must discover each other over CycloneDDS unicast and exchange topics/services.
#
# Two groups of cases share one configuration template (/usr/bin/ros2-unicast.sh):
#   base  - the two cases that established cross-process discovery (D34).
#   qos   - the 1C hardening set: reliability, QoS-policy mismatch, deadline,
#           participant-index scaling and auto index assignment.
#
# Measured facts behind the configuration live in apps/starry/ros2-yolo-notes/compat-issues.md (13-21) and the
# template's own comments; this script only consumes the template.
set -u

NODE=${ROS2_NODE_BIN:-/usr/bin/node}
PROBE=${ROS2_NETPROBE_BIN:-/usr/bin/netprobe}
LOGDIR=${CROSSPROC_LOGDIR:-/tmp}
BASE_DURATION=${CROSSPROC_BASE_DURATION:-40}
QOS_DURATION=${CROSSPROC_QOS_WINDOW:-20}
SCALE_DURATION=${CROSSPROC_SCALE_WINDOW:-40}
SKIP_BASE=${CROSSPROC_SKIP_BASE:-0}
SKIP_PROBE=${CROSSPROC_SKIP_PROBE:-0}

# The template is staged next to the node binary; override for host-side dry runs.
. "${ROS2_UC_LIB:-/usr/bin/ros2-unicast.sh}"

SUMMARY=''
FAIL=0

say() {
    echo "$1"
    SUMMARY="${SUMMARY}${1}
"
}

count_rx() {
    grep -c "Time: " "$1" 2>/dev/null || true
}

count_deadline() {
    grep -c "DEADLINE_MISSED" "$1" 2>/dev/null || true
}

count_incompat() {
    grep -c "INCOMPATIBLE_QOS" "$1" 2>/dev/null || true
}

# First delivery time of a listener, or "-" when it never matched. Pure shell on
# purpose: the rootfs ships a minimal busybox userland.
first_rx() {
    _line=$(grep -m1 "Time: " "$1" 2>/dev/null)
    if [ -z "$_line" ]; then
        echo "-"
        return
    fi
    echo "${_line##*Time: }"
}

# Event-driven windows: poll every second and stop as soon as the case's
# delivery criteria are met, up to the configured duration.
#
# A fixed window turned out to be host-load dependent: on a busy host DDS
# discovery takes >10 s instead of ~1 s, the same 40 s window then holds half
# as many messages and two cases failed although the link worked (observed on
# dev e7d8bd0cf, 2026-12-21). Waiting on the event rather than on the clock
# keeps the pass/fail independent of host speed.
poll_wait() {
    _pw_max=$1
    shift
    _pw_i=0
    while [ "$_pw_i" -lt "$_pw_max" ]; do
        if "$@"; then
            return 0
        fi
        sleep 1
        _pw_i=$((_pw_i + 1))
    done
    "$@"
}

rx_at_least() {
    [ "$(count_rx "$1")" -ge "$2" ]
}

svc_at_least() {
    [ "$(grep -c "Service responce" "$1" 2>/dev/null || true)" -ge "$2" ]
}

rx_svc_at_least() {
    rx_at_least "$1" "$2" && svc_at_least "$1" "$3"
}

rx_deadline_at_least() {
    rx_at_least "$1" "$2" && [ "$(count_deadline "$1")" -ge "$3" ]
}

three_rx_at_least() {
    rx_at_least "$1" "$4" && rx_at_least "$2" "$4" && rx_at_least "$3" "$4"
}

# spawn <index|auto> <logfile> [node args...]
spawn() {
    _idx=$1
    _log=$2
    shift 2
    eval "$(ros2_unicast_env "$_idx")"
    # $NODE is intentionally unquoted: a host-side dry run needs "qemu-riscv64 /path/node".
    $NODE "$@" > "$_log" 2>&1 &
    SPAWNED=$!
}

stop_all() {
    for _p in "$@"; do
        kill -TERM "$_p" 2>/dev/null
    done
    sleep 2
    for _p in "$@"; do
        kill -KILL "$_p" 2>/dev/null
    done
    wait 2>/dev/null
}

dump() {
    echo "--- $1 (head 3) ---"
    head -3 "$2" 2>/dev/null
    echo "--- $1 (tail 3) ---"
    tail -3 "$2" 2>/dev/null
}

# ---------------------------------------------------------------- base cases

case_two_proc_topic() {
    _tl=$LOGDIR/cp_talker.log
    _ll=$LOGDIR/cp_listener.log
    : > "$_tl"
    : > "$_ll"

    spawn 0 "$_tl" --role talker
    _tp=$SPAWNED
    sleep 3
    spawn 1 "$_ll" --role listener
    _lp=$SPAWNED
    poll_wait "$BASE_DURATION" rx_at_least "$_ll" 20
    stop_all "$_tp" "$_lp"

    _rx=$(count_rx "$_ll")
    say "ROS2_CROSSPROC_CASE two_proc_topic rx=$_rx window=${BASE_DURATION}s"
    if [ "${_rx:-0}" -ge 20 ]; then
        dump "listener" "$_ll"
        return 0
    fi
    dump "listener" "$_ll"
    dump "talker" "$_tl"
    return 1
}

case_three_proc_topic_service() {
    _tl=$LOGDIR/cp3_talker.log
    _ll=$LOGDIR/cp3_listener.log
    _sl=$LOGDIR/cp3_service.log
    : > "$_tl"
    : > "$_ll"
    : > "$_sl"

    spawn 2 "$_sl" --role service
    _sp=$SPAWNED
    sleep 2
    spawn 0 "$_tl" --role talker
    _tp=$SPAWNED
    sleep 2
    spawn 1 "$_ll" --role listener
    _lp=$SPAWNED
    poll_wait "$BASE_DURATION" rx_svc_at_least "$_ll" 20 12
    stop_all "$_tp" "$_lp" "$_sp"

    _rx=$(count_rx "$_ll")
    _sv=$(grep -c "Service responce" "$_ll" 2>/dev/null || true)
    say "ROS2_CROSSPROC_CASE three_proc_topic_service rx=$_rx svc=$_sv window=${BASE_DURATION}s"
    if [ "${_rx:-0}" -ge 20 ] && [ "${_sv:-0}" -ge 12 ]; then
        dump "listener" "$_ll"
        return 0
    fi
    dump "listener" "$_ll"
    dump "service" "$_sl"
    return 1
}

# ----------------------------------------------------------------- qos cases

# Both ends best_effort: the match must still happen (offered == requested).
case_qos_best_effort() {
    _tl=$LOGDIR/qos_be_talker.log
    _ll=$LOGDIR/qos_be_listener.log
    : > "$_tl"
    : > "$_ll"

    spawn 0 "$_tl" --role talker --reliability best_effort --depth 10
    _tp=$SPAWNED
    sleep 3
    spawn 1 "$_ll" --role listener --reliability best_effort --depth 10
    _lp=$SPAWNED
    poll_wait "$QOS_DURATION" rx_at_least "$_ll" 10
    stop_all "$_tp" "$_lp"

    _rx=$(count_rx "$_ll")
    say "ROS2_CROSSPROC_CASE qos_best_effort rx=$_rx window=${QOS_DURATION}s"
    if [ "${_rx:-0}" -ge 10 ]; then
        dump "listener" "$_ll"
        return 0
    fi
    dump "listener" "$_ll"
    dump "talker" "$_tl"
    return 1
}

# best_effort publisher vs reliable subscriber: DDS forbids the match, so the
# negative result is the proof that the policy actually reached the middleware.
case_qos_incompatible() {
    _tl=$LOGDIR/qos_incompat_talker.log
    _ll=$LOGDIR/qos_incompat_listener.log
    : > "$_tl"
    : > "$_ll"

    spawn 0 "$_tl" --role talker --reliability best_effort
    _tp=$SPAWNED
    sleep 3
    spawn 1 "$_ll" --role listener --reliability reliable --qos-events
    _lp=$SPAWNED
    sleep "$QOS_DURATION"
    stop_all "$_tp" "$_lp"

    _rx=$(count_rx "$_ll")
    _iq=$(count_incompat "$_ll")
    say "ROS2_CROSSPROC_CASE qos_incompatible rx=$_rx incompat_events=$_iq duration=${QOS_DURATION}s"
    # rx=0 alone is not evidence: discovery could have failed, or the listener
    # could have failed to create its subscription, and the case would still
    # "pass" without exercising QoS at all. The INCOMPATIBLE_QOS event is what
    # proves the requested policy reached the middleware (policy id 16).
    if [ "${_rx:-0}" -eq 0 ] && [ "${_iq:-0}" -ge 1 ]; then
        dump "listener" "$_ll"
        return 0
    fi
    dump "listener" "$_ll"
    dump "talker" "$_tl"
    return 1
}

# 1 Hz publisher against a 300 ms deadline: every gap must raise an event.
# Both ends carry the deadline on purpose -- requested (subscriber) is only
# compatible with an offered (publisher) value that is no larger, and the first
# attempt with an unset publisher deadline was rejected with policy 4 (deadline).
case_qos_deadline() {
    _tl=$LOGDIR/qos_deadline_talker.log
    _ll=$LOGDIR/qos_deadline_listener.log
    : > "$_tl"
    : > "$_ll"

    spawn 0 "$_tl" --role talker --deadline-ms 300
    _tp=$SPAWNED
    sleep 3
    spawn 1 "$_ll" --role listener --deadline-ms 300 --qos-events
    _lp=$SPAWNED
    poll_wait "$QOS_DURATION" rx_deadline_at_least "$_ll" 5 3
    stop_all "$_tp" "$_lp"

    _rx=$(count_rx "$_ll")
    _dm=$(count_deadline "$_ll")
    say "ROS2_CROSSPROC_CASE qos_deadline rx=$_rx deadline_events=$_dm window=${QOS_DURATION}s"
    if [ "${_rx:-0}" -ge 5 ] && [ "${_dm:-0}" -ge 3 ]; then
        dump "listener" "$_ll"
        return 0
    fi
    dump "listener" "$_ll"
    return 1
}

# Four processes, four fixed indexes: is the port range the real limit or is
# the hand-assigned index an artefact of the earlier debugging?
#
# First run (20 s window, three listeners started back to back) gave 11/12/2:
# the third listener only matched in the last second of the window, so the
# failure was discovery *latency*, not a port collision. This case therefore
# staggers the starts and uses a longer window, and prints the first delivery
# time of every listener so a latency regression stays visible.
case_scale_four_proc() {
    _tl=$LOGDIR/scale_talker.log
    _l1=$LOGDIR/scale_l1.log
    _l2=$LOGDIR/scale_l2.log
    _l3=$LOGDIR/scale_l3.log
    : > "$_tl"
    : > "$_l1"
    : > "$_l2"
    : > "$_l3"

    spawn 0 "$_tl" --role talker
    _tp=$SPAWNED
    sleep 3
    spawn 1 "$_l1" --role listener
    _p1=$SPAWNED
    sleep 2
    spawn 2 "$_l2" --role listener
    _p2=$SPAWNED
    sleep 2
    spawn 3 "$_l3" --role listener
    _p3=$SPAWNED
    poll_wait "$SCALE_DURATION" three_rx_at_least "$_l1" "$_l2" "$_l3" 10
    stop_all "$_tp" "$_p1" "$_p2" "$_p3"

    _r1=$(count_rx "$_l1")
    _r2=$(count_rx "$_l2")
    _r3=$(count_rx "$_l3")
    _f1=$(first_rx "$_l1")
    _f2=$(first_rx "$_l2")
    _f3=$(first_rx "$_l3")
    say "ROS2_CROSSPROC_CASE scale_four_proc rx=$_r1/$_r2/$_r3 first=$_f1/$_f2/$_f3 window=${SCALE_DURATION}s"
    if [ "${_r1:-0}" -ge 10 ] && [ "${_r2:-0}" -ge 10 ] && [ "${_r3:-0}" -ge 10 ]; then
        return 0
    fi
    dump "listener1" "$_l1"
    dump "listener2" "$_l2"
    dump "listener3" "$_l3"
    return 1
}

# auto index: if CycloneDDS assigns non-colliding indexes on its own, the manual
# per-process index in the template is only needed as a determinism aid.
case_auto_index() {
    _tl=$LOGDIR/auto_talker.log
    _ll=$LOGDIR/auto_listener.log
    : > "$_tl"
    : > "$_ll"

    spawn auto "$_tl" --role talker
    _tp=$SPAWNED
    sleep 3
    spawn auto "$_ll" --role listener
    _lp=$SPAWNED
    poll_wait "$QOS_DURATION" rx_at_least "$_ll" 10
    stop_all "$_tp" "$_lp"

    _rx=$(count_rx "$_ll")
    say "ROS2_CROSSPROC_CASE auto_index rx=$_rx window=${QOS_DURATION}s"
    if [ "${_rx:-0}" -ge 10 ]; then
        return 0
    fi
    dump "listener" "$_ll"
    return 1
}

# ---------------------------------------------------------------------- main

echo "===== net probe ====="
if [ "$SKIP_PROBE" = "1" ]; then
    echo "SKIPPED"
else
    $PROBE 2>&1
fi
echo "===== discovery config ====="
eval "$(ros2_unicast_env 0)"
echo "ROS_AUTOMATIC_DISCOVERY_RANGE=$ROS_AUTOMATIC_DISCOVERY_RANGE"
echo "CYCLONEDDS_URI=$CYCLONEDDS_URI"

run_case() {
    _name=$1
    if "case_$_name"; then
        say "CASE $_name OK"
    else
        say "CASE $_name FAILED"
        if [ "$_name" = "auto_index" ]; then
            # Informational: auto assignment is a convenience, not a requirement.
            say "CASE $_name NOTED (auto index unsupported; fixed index stays mandatory)"
        else
            FAIL=1
        fi
    fi
}

if [ "$SKIP_BASE" != "1" ]; then
    run_case two_proc_topic
    run_case three_proc_topic_service
fi
run_case qos_best_effort
run_case qos_incompatible
run_case qos_deadline
run_case scale_four_proc
run_case auto_index

echo "===== summary ====="
printf '%s' "$SUMMARY"

if [ "$FAIL" -eq 0 ]; then
    echo "ROS2_CROSSPROC_TEST_PASSED"
    exit 0
fi

echo "ROS2_CROSSPROC_TEST_FAILED"
exit 0
