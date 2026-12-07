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

exec python3 /usr/bin/nodecode_harness.py \
    --binary /opt/nodecode/nodecode \
    --root /tmp/nodecode-harness
