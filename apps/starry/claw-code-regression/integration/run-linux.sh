#!/usr/bin/env bash
# Run the same static integration executable on Linux with a private /tmp.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE="$(cd "$HERE/../../../.." && pwd)"
TARGET_DIR="$WORKSPACE/target/harness-linux"

# Keep this deterministic entry point independent of personal model credentials.
unset CLAW_API_KEY CLAW_API_BASE_URL CLAW_API_MODEL
export RUSTFLAGS="-C target-feature=+crt-static"
cargo build --release --manifest-path "$HERE/rust/Cargo.toml" \
    --target x86_64-unknown-linux-musl --target-dir "$TARGET_DIR"

# The existing integration uses /tmp/claw and /tmp/work. A private mount
# namespace prevents the suite from touching unrelated host temporary files.
# Namespace creation failure is an error; do not silently run without isolation.
exec unshare --user --map-root-user --mount --fork --propagation private \
    sh -eu -c '
        mount -t tmpfs tmpfs /tmp
        export HOME=/tmp/harness-home
        export XDG_CONFIG_HOME="$HOME/.config"
        export XDG_CACHE_HOME="$HOME/.cache"
        export XDG_DATA_HOME="$HOME/.local/share"
        export XDG_STATE_HOME="$HOME/.local/state"
        export CLAW_CONFIG_HOME="$HOME/.claw"
        export CLAUDE_CONFIG_HOME="$HOME/.claude"
        export CLAUDE_CONFIG_DIR="$HOME/.claude"
        mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" \
            "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$CLAW_CONFIG_HOME" "$CLAUDE_CONFIG_DIR"
        exec "$@"
    ' sh \
    timeout 900 "$TARGET_DIR/x86_64-unknown-linux-musl/release/claw-test"
