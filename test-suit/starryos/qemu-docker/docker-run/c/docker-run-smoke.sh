#!/bin/sh
# Phase 4 driver of the StarryOS docker bring-up plan
# (docs/design/docker-startup.md): starts dockerd, loads the hello-world image
# and runs a container through `docker run`. Every shell-level failure prints
# DOCKER_RUN_SHELL_FAIL and is counted into the exit status, so a real failure
# never exits zero.

fails=0
mark() {
    echo "DOCKER_RUN_SHELL_FAIL $1"
    fails=$((fails + 1))
}

DOCKER_DIR=/opt/docker
export PATH="$DOCKER_DIR:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
export DOCKER_HOST=unix:///run/docker.sock
# `docker run` blocks until the container exits; bound each CLI call so a hung
# daemon cannot stall the case until the outer timeout.
cli() {
    timeout -k 5 90 "$DOCKER_DIR/docker" "$@"
}

echo DOCKER_RUN_SHELL_BEGIN

for tool in dockerd docker containerd containerd-shim-runc-v2 runc \
    runc-rootless docker-proxy docker-init; do
    [ -x "$DOCKER_DIR/$tool" ] || mark "tool-$tool"
done
[ -s "$DOCKER_DIR/hello-world-load.tar" ] || mark image-asset

# runc reads the cgroup hierarchy from mountinfo; the kernel mounts cgroup2
# lazily, so the mount must exist before any container is created.
mkdir -p /run/containerd /var/lib/containerd /var/lib/docker /etc/docker /sys/fs/cgroup
mountpoint -q /sys/fs/cgroup 2>/dev/null || mount -t cgroup2 none /sys/fs/cgroup ||
    mark cgroup2-mount

# Flags match what this kernel can honour, and each has a concrete reason:
# - vfs: no overlayfs, so the default graph driver cannot be used;
# - no iptables/ip6tables and no bridge: no netfilter, so Docker networking is
#   unavailable and the daemon must not try to program it;
# - --ip-forward=false: the kernel performs no IPv4 forwarding and reports so
#   through /proc/sys/net/ipv4/ip_forward; this keeps dockerd from trying to
#   enable it;
# - runc-rootless as the default runtime: non-rootless runc programs the
#   cgroup-v2 device controller, whose `bpf(2)` family the kernel refuses with
#   EOPNOTSUPP instead of acknowledging a policy that never takes effect.
"$DOCKER_DIR/dockerd" --storage-driver=vfs --iptables=false --ip6tables=false \
    --bridge=none --ip-forward=false \
    --add-runtime runc-rootless="$DOCKER_DIR/runc-rootless" \
    --default-runtime=runc-rootless >/tmp/dockerd.log 2>&1 &
dockerd_pid=$!
echo "dockerd pid=$dockerd_pid"

i=0
while [ "$i" -lt 60 ] && [ ! -S /run/docker.sock ]; do
    sleep 1
    i=$((i + 1))
done

if [ -S /run/docker.sock ]; then
    echo "DOCKER_RUN_SOCKET_READY"
    # The socket file appears before the daemon serves requests; poll until
    # `docker version` reports the server instead of racing the API startup.
    ready=0
    i=0
    while [ "$i" -lt 60 ]; do
        if timeout -k 2 3 "$DOCKER_DIR/docker" version >/tmp/docker-version.log 2>&1 &&
            grep -q '^Server:' /tmp/docker-version.log; then
            ready=1
            break
        fi
        sleep 1
        i=$((i + 1))
    done
    if [ "$ready" = "1" ]; then
        echo "DOCKER_RUN_SERVER_OK"
    else
        cat /tmp/docker-version.log
        echo "---- dockerd log ----"
        tail -n 15 /tmp/dockerd.log | cut -c1-1000
        echo "---- end dockerd log ----"
        mark docker-version
    fi

    cli load -i "$DOCKER_DIR/hello-world-load.tar" || mark docker-load
    cli image ls 2>/dev/null | grep -q hello-world || mark docker-image-listed

    # hello-world exits by itself after printing its banner.
    cli run --rm hello-world >/tmp/docker-run.log 2>&1
    run_status=$?
    cat /tmp/docker-run.log
    if [ "$run_status" -eq 0 ] && grep -q '^Hello from Docker!' /tmp/docker-run.log; then
        echo "DOCKER_RUN_HELLO_OK"
    else
        mark "docker-run-status=$run_status"
        echo "---- dockerd log ----"
        tail -n 8 /tmp/dockerd.log | cut -c1-300
        echo "---- end dockerd log ----"
    fi
else
    mark dockerd-not-ready
fi

kill "$dockerd_pid" 2>/dev/null
wait "$dockerd_pid" 2>/dev/null

if [ "$fails" -ne 0 ]; then
    echo "DOCKER_RUN_FAILED: status=$fails"
    exit 1
fi
echo DOCKER_RUN_PASSED
