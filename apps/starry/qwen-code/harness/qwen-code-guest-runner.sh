#!/bin/sh
set -eu

WORK_ROOT="$(mktemp -d /tmp/qwen-code-starry-run.XXXXXX)"
mkdir -p "$WORK_ROOT/home" "$WORK_ROOT/tmp"
chmod 0700 "$WORK_ROOT" "$WORK_ROOT/home" "$WORK_ROOT/tmp"

cleanup() {
    rm -rf "$WORK_ROOT"
}
trap cleanup EXIT INT TERM

RC=0
env -i \
    PATH="/usr/local/bin:/usr/bin:/bin:/sbin" \
    HOME="$WORK_ROOT/home" \
    TMPDIR="$WORK_ROOT/tmp" \
    XDG_CONFIG_HOME="$WORK_ROOT/home/.config" \
    XDG_CACHE_HOME="$WORK_ROOT/home/.cache" \
    XDG_DATA_HOME="$WORK_ROOT/home/.local/share" \
    XDG_STATE_HOME="$WORK_ROOT/home/.local/state" \
    LANG="C.UTF-8" \
    LC_ALL="C.UTF-8" \
    TERM="dumb" \
    NO_COLOR="1" \
    CI="1" \
    QWEN_CODE_SUPPRESS_YOLO_WARNING="1" \
    /usr/bin/node /usr/bin/qwen-code-harness.mjs \
        --mode all \
        --platform starryos \
        --qwen-entry /opt/qwen-code/cli-entry.js \
        --require-rg || RC=$?
exit "$RC"
