#!/bin/sh
# Use on a fresh StarryOS initramfs without a running udev daemon.
set -eu
mkdir -p /run/udev/data
for node in /dev/input/event*; do
    [ -c "$node" ] || continue
    sys=/sys/class/input/${node##*/}
    dev=$(cat "$sys/dev")
    {
        echo I:1
        sed -n 's/^ID_INPUT/E:ID_INPUT/p' "$sys/uevent"
    } > "/run/udev/data/c$dev"
done
