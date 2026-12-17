#!/bin/sh
set -eu
cd /usr/libexec/nested-qemu
echo "NESTED_OUTER $(uname -m)"
if test -f ./codex.sh; then
    env -i PATH=/usr/bin:/bin SHELL=/bin/sh TERM=xterm-256color sh ./codex.sh
else
    sh ./boot.sh
fi
echo NESTED_BOOT_PASSED
