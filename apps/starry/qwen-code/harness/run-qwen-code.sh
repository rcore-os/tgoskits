#!/bin/sh
# Guest-side entry point for the qwen-code app. Runs the same harness the Linux
# baseline runs, against the toolchain staged by prebuild.sh.
set -eu

export HOME=/root
export TMPDIR=/tmp
export LANG=C.UTF-8
export LC_ALL=C.UTF-8
export TERM=dumb
export NO_COLOR=1
export CI=1
export QWEN_CODE_SUPPRESS_YOLO_WARNING=1
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin

mkdir -p "$TMPDIR"
exec /usr/bin/node /usr/libexec/qwen-code/qwen-code-harness.mjs --platform starry --require-rg
