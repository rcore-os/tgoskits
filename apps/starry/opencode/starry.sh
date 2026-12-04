#!/usr/bin/env bash
set -eu
exec >"/logs/starry-$OPENCODE_CASE.log" 2>&1
config=/tmp/opencode-qemu.toml
machine=q35
cpu=max
if [[ -c /dev/kvm ]]; then
    machine=q35,accel=kvm
    cpu=host
fi
network=user,id=net0,restrict=on
if [[ "$OPENCODE_CASE" != offline ]]; then
    # Slirp's host alias reaches the relay in this container's network namespace.
    network=user,id=net0
fi
sed -e "s/\"q35\"/\"$machine\"/" -e "s/\"max\"/\"$cpu\"/" -e "s/user,id=net0,restrict=on/$network/" \
    apps/starry/opencode/qemu-x86_64.toml > "$config"
exec cargo xtask starry app qemu -t opencode --arch x86_64 --qemu-config "$config"
