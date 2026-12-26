#!/bin/sh
set -eu
program=/usr/lib/starry-test-suit/test-credential-scope
if [ "$#" -gt 0 ]; then
    exec "$program" "$@"
fi
"$program"
# Supported cases inspect the new image instead of returning after observation.
"$program" --ordinary-exec-boundary-check supported
# Actual set-ID identity changes remain an explicit unsupported contract.
exec "$program" --ordinary-exec-boundary-check setid
