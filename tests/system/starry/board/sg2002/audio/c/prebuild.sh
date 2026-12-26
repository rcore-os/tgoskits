#!/bin/sh
set -eu

if [ ! -f "$STARRY_STAGING_ROOT/usr/include/sound/asound.h" ]; then
    apk add linux-headers
fi
test -f "$STARRY_STAGING_ROOT/usr/include/sound/asound.h"
