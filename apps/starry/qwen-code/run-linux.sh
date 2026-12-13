#!/usr/bin/env bash
# Run the shared Qwen Code 0.29.7 L1 + L2 Mock-LLM functional test suite on Linux
# inside an isolated loopback-only network namespace with no external API access.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE="$(cd "$HERE/../../.." && pwd)"

QWEN_VERSION="0.29.7"
QWEN_SHA256="b88af82c858d6adc0f60da7e57a621e30f18a32fb59185812e77498e6dba2af1"
QWEN_URL="https://registry.npmjs.org/@qwen-code/qwen-code/-/qwen-code-${QWEN_VERSION}.tgz"

ASSET_DIR="$WORKSPACE/target/qwen-code/assets/${QWEN_VERSION}"
TARBALL="$ASSET_DIR/qwen-code-${QWEN_VERSION}.tgz"
RUNTIME_DIR="$WORKSPACE/target/qwen-code/linux-runtime/${QWEN_VERSION}"

verify_sha256() {
    local expected="$1"
    local file="$2"
    local actual
    actual="$(sha256sum "$file" | awk '{print $1}')"
    [[ "$actual" = "$expected" ]]
}

ensure_node_bin() {
    local node_bin
    node_bin="$(command -v node || true)"
    if [[ -z "$node_bin" ]]; then
        echo "error: node (>=22) is required on PATH" >&2
        exit 1
    fi
    printf '%s\n' "$node_bin"
}

prepare_qwen_runtime() {
    mkdir -p "$ASSET_DIR"
    if [[ -f "$TARBALL" ]] && verify_sha256 "$QWEN_SHA256" "$TARBALL"; then
        echo "linux-runner: reusing verified tarball $TARBALL"
    else
        echo "linux-runner: downloading @qwen-code/qwen-code@${QWEN_VERSION}..."
        local tmp_dl
        tmp_dl="$(mktemp "$ASSET_DIR/qwen-code.XXXXXX.tgz")"
        trap 'rm -f "$tmp_dl"' RETURN
        curl -fsSL "$QWEN_URL" -o "$tmp_dl"
        if ! verify_sha256 "$QWEN_SHA256" "$tmp_dl"; then
            echo "error: SHA-256 mismatch for $QWEN_URL" >&2
            exit 1
        fi
        mv -f "$tmp_dl" "$TARBALL"
        trap - RETURN
    fi

    if [[ -f "$RUNTIME_DIR/package/cli-entry.js" && -f "$RUNTIME_DIR/.sha256" ]] \
        && [[ "$(cat "$RUNTIME_DIR/.sha256")" = "$QWEN_SHA256" ]]; then
        echo "linux-runner: reusing extracted runtime in $RUNTIME_DIR"
        return 0
    fi

    local stage_dir
    stage_dir="$(mktemp -d "$WORKSPACE/target/qwen-code/linux-stage.XXXXXX")"
    tar -xzf "$TARBALL" -C "$stage_dir"
    if [[ ! -f "$stage_dir/package/cli-entry.js" ]]; then
        rm -rf "$stage_dir"
        echo "error: extracted tarball missing package/cli-entry.js" >&2
        exit 1
    fi
    printf '%s\n' "$QWEN_SHA256" > "$stage_dir/.sha256"
    rm -rf "$RUNTIME_DIR"
    mkdir -p "$(dirname "$RUNTIME_DIR")"
    mv "$stage_dir" "$RUNTIME_DIR"
}

NODE_BIN="$(ensure_node_bin)"
NODE_DIR="$(dirname "$NODE_BIN")"
prepare_qwen_runtime

WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/qwen-code-linux-run.XXXXXX")"
chmod 0700 "$WORK_ROOT"
mkdir -p "$WORK_ROOT/home" "$WORK_ROOT/tmp" "$WORK_ROOT/bin"
chmod 0700 "$WORK_ROOT/home" "$WORK_ROOT/tmp"

cleanup() {
    rm -rf "$WORK_ROOT"
}
trap cleanup EXIT INT TERM

cat > "$WORK_ROOT/bin/qwen" <<EOF
#!/bin/sh
exec "$NODE_BIN" "$RUNTIME_DIR/package/cli-entry.js" "\$@"
EOF
chmod 0755 "$WORK_ROOT/bin/qwen"

EXTRA_ARGS=("$@")
CTRL_PATH="$WORK_ROOT/bin:$NODE_DIR:/usr/local/bin:/usr/bin:/bin"

# Run inside an isolated loopback-only network namespace so external API calls
# are physically impossible. If unshare is unavailable or blocked, fail loudly.
if ! command -v unshare >/dev/null 2>&1; then
    echo "error: unshare is required for loopback-only network isolation on Linux" >&2
    exit 1
fi

RC=0
unshare --user --map-root-user --net --fork \
    bash -euo pipefail -c '
        if command -v ip >/dev/null 2>&1; then
            ip link set lo up
        elif command -v ifconfig >/dev/null 2>&1; then
            ifconfig lo 127.0.0.1 up
        else
            echo "error: neither ip nor ifconfig available to bring up loopback lo" >&2
            exit 1
        fi
        exec "$@"
    ' bash \
    env -i \
        PATH="$CTRL_PATH" \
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
        "$NODE_BIN" "$HERE/harness/qwen-code-harness.mjs" \
            --mode all \
            --platform linux \
            --qwen-entry "$RUNTIME_DIR/package/cli-entry.js" \
            "${EXTRA_ARGS[@]}" || RC=$?
exit "$RC"
