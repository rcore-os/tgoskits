#!/bin/sh
# Single source of truth for the CycloneDDS unicast configuration that makes
# cross-process node discovery work on StarryOS.
#
# Each line of the profile answers one measured failure (see apps/starry/ros2-yolo-notes/compat-issues.md items 13-16):
#   - AllowMulticast=false: StarryOS has no IP_MULTICAST_* socket options.
#   - Interfaces pinned to lo: the LOCALHOST profile leaves the interface
#     automatic and picks eth0, which cannot carry 127.0.0.1 traffic in QEMU.
#   - Fixed ParticipantIndex: the default ParticipantGain=2 lets two processes
#     collide on the same port range.
#   - SPDPInterval=5s: the DDS default is 30s, longer than a short test window.
#
# Usage (source it, then eval one line -- it does not touch the caller's env):
#   . /usr/bin/ros2-unicast.sh
#   eval "$(ros2_unicast_env 3)"     # participant index 3
#
# Overridable for other carriers (tap network / real board):
#   ROS2_UC_INDEX      default participant index (default 0; "auto" is legal)
#   ROS2_UC_IFACE      network interface (default lo; use eth0 behind a tap)
#   ROS2_UC_PEERS      space separated peer addresses (default 127.0.0.1)
#   ROS2_UC_SPDP       SPDP interval (default 5s)
#   ROS2_UC_MULTICAST  true|false (default false)

ros2_unicast_uri() {
    _idx=${1:-${ROS2_UC_INDEX:-0}}
    _iface=${ROS2_UC_IFACE:-lo}
    _peers=${ROS2_UC_PEERS:-127.0.0.1}
    _spdp=${ROS2_UC_SPDP:-5s}
    _mcast=${ROS2_UC_MULTICAST:-false}
    _peer_xml=''
    for _p in $_peers; do
        _peer_xml="$_peer_xml<Peer address=\"$_p\"/>"
    done
    printf '<CycloneDDS><Domain><General><AllowMulticast>%s</AllowMulticast><Interfaces><NetworkInterface name="%s" multicast="%s"/></Interfaces></General><Discovery><ParticipantIndex>%s</ParticipantIndex><SPDPInterval>%s</SPDPInterval><Peers>%s</Peers></Discovery></Domain></CycloneDDS>' \
        "$_mcast" "$_iface" "$_mcast" "$_idx" "$_spdp" "$_peer_xml"
}

ros2_unicast_env() {
    printf 'export ROS_AUTOMATIC_DISCOVERY_RANGE=LOCALHOST\n'
    printf "export CYCLONEDDS_URI='%s'\n" "$(ros2_unicast_uri "${1:-}")"
}
