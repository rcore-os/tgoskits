#!/bin/sh
set -eu
program=/usr/lib/starry-test-suit/test-credential-scope
if [ "$#" -gt 0 ]; then
    exec "$program" "$@"
fi
"$program"
# Supported cases inspect the new image instead of returning after observation.
"$program" --ordinary-exec-boundary-check supported
# A set-user-ID transition to root remains unsupported.
exec "$program" --ordinary-exec-boundary-check setid
