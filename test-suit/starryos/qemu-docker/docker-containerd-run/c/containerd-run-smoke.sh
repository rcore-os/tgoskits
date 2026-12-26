#!/bin/sh
# Phase 3 driver of the StarryOS docker bring-up plan
# (docs/design/docker-startup.md): starts containerd, imports a busybox OCI
# image and runs a container through the containerd shim (ttrpc over AF_UNIX)
# and runc. Every shell-level failure prints CONTAINERD_RUN_SHELL_FAIL and is
# counted into the exit status, so a real failure never exits zero.

fails=0
mark() {
    echo "CONTAINERD_RUN_SHELL_FAIL $1"
    fails=$((fails + 1))
}

CONTAINERD_DIR=/opt/containerd
export PATH="$CONTAINERD_DIR:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
export CONTAINERD_ADDRESS=/run/containerd/containerd.sock
IMAGE=busybox:1.36.1

echo CONTAINERD_RUN_SHELL_BEGIN

for tool in "$CONTAINERD_DIR/containerd" "$CONTAINERD_DIR/ctr" \
    "$CONTAINERD_DIR/containerd-shim-runc-v2" "$CONTAINERD_DIR/runc-rootless" \
    /usr/sbin/runc; do
    [ -x "$tool" ] || mark "tool-$tool"
done

# runc reads the cgroup hierarchy from mountinfo; the kernel mounts cgroup2
# lazily, so the mount must exist before any container is created.
mkdir -p /run/containerd /var/lib/containerd /sys/fs/cgroup
mountpoint -q /sys/fs/cgroup 2>/dev/null || mount -t cgroup2 none /sys/fs/cgroup ||
    mark cgroup2-mount

"$CONTAINERD_DIR/containerd" --log-level=warn >/tmp/containerd.log 2>&1 &
containerd_pid=$!
echo "containerd pid=$containerd_pid"

i=0
while [ "$i" -lt 30 ]; do
    [ -S "$CONTAINERD_ADDRESS" ] && break
    if ! kill -0 "$containerd_pid" 2>/dev/null; then
        echo "---- containerd log ----"
        tail -n 40 /tmp/containerd.log
        echo "---- end containerd log ----"
        mark containerd-exited
        break
    fi
    sleep 1
    i=$((i + 1))
done

if [ -S "$CONTAINERD_ADDRESS" ]; then
    echo "CONTAINERD_RUN_SOCKET_READY"
    "$CONTAINERD_DIR/ctr" version || mark ctr-version

    "$CONTAINERD_DIR/ctr" images import "$CONTAINERD_DIR/busybox-oci.tar" ||
        mark ctr-import
    "$CONTAINERD_DIR/ctr" images ls | grep -q "$IMAGE" || mark ctr-image-listed

    # `--cpu-shares 0`: the default shares value makes runc write cpu.weight,
    # which this kernel's cgroup v2 does not expose. `--runc-binary` selects the
    # rootless wrapper so runc skips the unsupported device controller.
    "$CONTAINERD_DIR/ctr" run --runc-binary "$CONTAINERD_DIR/runc-rootless" \
        --cpu-shares 0 --rm "$IMAGE" containerd-echo /bin/echo hello-from-containerd \
        >/tmp/ctr-run.log 2>&1
    run_status=$?
    if [ "$run_status" -eq 0 ] && grep -q '^hello-from-containerd$' /tmp/ctr-run.log; then
        echo "CONTAINERD_RUN_ECHO_OK"
    else
        echo "---- ctr run failed (status=$run_status) ----"
        cat /tmp/ctr-run.log
        echo "---- containerd log ----"
        tail -n 40 /tmp/containerd.log
        echo "---- end logs ----"
        mark "ctr-run-status=$run_status"
    fi
else
    mark containerd-not-ready
fi

kill "$containerd_pid" 2>/dev/null
wait "$containerd_pid" 2>/dev/null

if [ "$fails" -ne 0 ]; then
    echo "CONTAINERD_RUN_FAILED: status=$fails"
    exit 1
fi
echo CONTAINERD_RUN_PASSED
