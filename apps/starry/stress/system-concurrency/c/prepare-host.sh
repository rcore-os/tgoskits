#!/bin/sh
set -eu

cd ../../../../../tests/system/starry
(cd common && sh runner/prepare-system-runner.sh)
mkdir "$AXBUILD_HOST_ASSETS/projects"
cd qemu/standard/system
# Copy the actual sources into the hashed host inputs of this app.
cp -R ipc/test-rawmutex-handoff \
    fs/test-vfs-concurrent-path-ops \
    devices/dynamic-debug-control \
    devices/test-tty-foreground-read \
    fs/sigkill-fcntl-race \
    ipc/sigkill-epoll-race \
    ipc/sigkill-sysv-msg-race \
    memory/mm-transition-safety "$AXBUILD_HOST_ASSETS/projects/"
