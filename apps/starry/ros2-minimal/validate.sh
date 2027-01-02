#!/bin/sh
# Stability check for the rclcpp node on StarryOS.
#
# M1 wants "nodes exchange topics stably and repeatably", not "one message
# arrived once". The example node publishes every second and the subscriber
# issues a service request as soon as it sees a second message, so the pass
# bar is at least 10 topic deliveries and 8 service round-trips.
#
# The window is event-driven: poll the counters every second and stop as soon
# as both bars are reached, with the same 20 s upper limit. A fixed sleep of
# 20 s makes the result depend on host speed -- DDS discovery takes ~1 s on an
# idle host but can take >10 s on a loaded one, leaving too little delivery
# time inside the same window (same reason ros2-crossproc uses poll_wait).
set -u

WINDOW=${ROS2_MINIMAL_WINDOW:-20}
export ROS_AUTOMATIC_DISCOVERY_RANGE=OFF

log=/tmp/ros2-node.log
: > "$log"

/usr/bin/node > "$log" 2>&1 &
pid=$!

waited=0
while [ "$waited" -lt "$WINDOW" ]; do
    times=$(grep -c "Time: " "$log" 2>/dev/null || true)
    svcs=$(grep -c "Service responce" "$log" 2>/dev/null || true)
    if [ "${times:-0}" -ge 10 ] && [ "${svcs:-0}" -ge 8 ]; then
        echo "WAIT time>=10 service>=8 after ${waited}s"
        break
    fi
    sleep 1
    waited=$((waited + 1))
done

kill -TERM "$pid" 2>/dev/null
sleep 2
kill -KILL "$pid" 2>/dev/null
wait "$pid" 2>/dev/null

times=$(grep -c "Time: " "$log" 2>/dev/null || true)
svcs=$(grep -c "Service responce" "$log" 2>/dev/null || true)
echo "ROS2_MINIMAL_COUNTS time=$times service=$svcs"

if [ "${times:-0}" -ge 10 ] && [ "${svcs:-0}" -ge 8 ]; then
    head -3 "$log"
    tail -4 "$log"
    echo "ROS2_MINIMAL_TEST_PASSED"
else
    echo "--- node log ---"
    cat "$log"
    echo "ROS2_MINIMAL_TEST_FAILED"
fi
