#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu
install -d "$STARRY_OVERLAY_DIR/usr/bin"
x86_64-linux-musl-gcc -O2 -static -pthread -Wall -Wextra -Werror \
    "$STARRY_APP_DIR/latency.c" -o "$STARRY_OVERLAY_DIR/usr/bin/loopback-latency"
