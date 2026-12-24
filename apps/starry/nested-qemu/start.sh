#!/bin/sh
set -eu
cd /usr/libexec/nested-qemu
echo "NESTED_OUTER $(uname -m)"
if test -f ./codex.sh; then
    env -i PATH=/usr/bin:/bin SHELL=/bin/sh TERM=xterm-256color sh ./codex.sh
    echo NESTED_BOOT_PASSED
else
    sh ./boot.sh
    printf 'NESTED_BOOT_PASSED arch=%s boot=%s\n' "$(cat inner-arch)" "$(cat boot-id)"
fi
