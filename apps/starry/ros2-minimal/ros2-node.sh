#!/bin/sh
# Wrapper that always reports the node's exit status on its own line so the
# xtask shell check can assert on it.
#
# StarryOS has no IP_MULTICAST_* socket options, so CycloneDDS cannot create its
# multicast transmit/receive connections. Turning the automatic discovery range
# OFF makes rmw_cyclonedds_cpp emit <AllowMulticast>false</AllowMulticast> and
# tag the domain, so the participant only uses unicast sockets. The three nodes
# live in one process and communicate intra-process, so no peer is needed.
export ROS_AUTOMATIC_DISCOVERY_RANGE=OFF

/usr/bin/node "$@"
rc=$?
echo "ROS2_MINIMAL_DONE RC=$rc"
exit 0
