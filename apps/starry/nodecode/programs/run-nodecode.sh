#!/bin/sh
# Guest entry for the automated Nodecode harness.  The Python driver creates
# a fresh run-* directory under /tmp/nodecode-harness, with its own isolated
# HOME/NODECODE_HOME/store, and prints TEST PASSED only after every check
# succeeds.
set -eu

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export LANG=C.UTF-8
export LC_ALL=C.UTF-8

if ! command -v python3 >/dev/null 2>&1; then
    echo "TEST FAILED: python3 not found" >&2
    exit 1
fi

if python3 /usr/bin/nodecode_harness.py \
    --binary /opt/nodecode/nodecode \
    --root /tmp/nodecode-harness; then
    exit 0
else
    rc=$?
    echo "TEST FAILED: harness exited $rc" >&2
    exit "$rc"
fi
