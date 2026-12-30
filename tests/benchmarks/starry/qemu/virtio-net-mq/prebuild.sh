#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu
compiler=${NET_MQ_CC:-x86_64-linux-musl-gcc}
if ! command -v "$compiler" >/dev/null && [ -x "/opt/x86_64-linux-musl-cross/bin/$compiler" ]; then
    compiler="/opt/x86_64-linux-musl-cross/bin/$compiler"
fi
install -d "$STARRY_OVERLAY_DIR/usr/bin"
"$compiler" -std=c11 -O2 -static -Wall -Wextra -Werror "$STARRY_APP_DIR/guest.c" \
    -o "$STARRY_OVERLAY_DIR/usr/bin/net-mq"
install -m755 "$STARRY_APP_DIR/guest.sh" "$STARRY_OVERLAY_DIR/usr/bin/net-mq-run"
