#!/bin/sh
set -eu
program=/usr/lib/starry-test-suit/bug-prctl-keepcaps
if [ "$#" -gt 0 ]; then
    exec "$program" "$@"
fi
"$program"
exec "$program" --ordinary-exec-boundary-check
