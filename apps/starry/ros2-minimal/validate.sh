#!/bin/sh
# Stability check for the rclcpp node on StarryOS.
#
# M1 wants "nodes exchange topics stably and repeatably", not "one message
# arrived once". The example node publishes every second and the subscriber
# issues a service request as soon as it sees a second message, so a 20 s run
# must produce at least 10 topic deliveries and 8 service round-trips.
set -u

export ROS_AUTOMATIC_DISCOVERY_RANGE=OFF

log=/tmp/ros2-node.log
: > "$log"

/usr/bin/node > "$log" 2>&1 &
pid=$!
sleep 20
kill -TERM "$pid" 2>/dev/null
sleep 2
kill -KILL "$pid" 2>/dev/null
wait "$pid" 2>/dev/null

times=$(grep -c "Time: " "$log")
svcs=$(grep -c "Service responce" "$log")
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
