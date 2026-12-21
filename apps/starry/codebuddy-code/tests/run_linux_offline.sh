#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
cli="${CODEBUDDY_CLI:-$repo_root/target/codebuddy/install/node_modules/@tencent-ai/codebuddy-code/bin/codebuddy}"
if [[ ! -x "$cli" ]]; then
    echo "error: CodeBuddy CLI not found at $cli" >&2
    echo "run: CODEBUDDY_PACKAGE_TGZ=... bash apps/starry/codebuddy-code/prepare_codebuddy_assets.sh" >&2
    exit 1
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/codebuddy-linux-offline.XXXXXX")"
trap 'rm -rf "$work"' EXIT
export HOME="$work/home"
export CODEBUDDY_CONFIG_DIR="$work/config"
export XDG_CONFIG_HOME="$work/xdg-config"
export XDG_CACHE_HOME="$work/xdg-cache"
export XDG_DATA_HOME="$work/xdg-data"
export LANG=C LC_ALL=C
export CODEBUDDY_CODE_ENABLE_TELEMETRY=0
export CODEBUDDY_DISABLE_TRACE_COLLECTOR=1
export CODEBUDDY_REMOTE_CONFIG_DISABLED=1
export CODEBUDDY_DISABLE_AUTO_MEMORY=1
export CODEBUDDY_BASE_URL=http://127.0.0.1:9
export HTTP_PROXY=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 all_proxy=http://127.0.0.1:9
mkdir -p "$HOME" "$CODEBUDDY_CONFIG_DIR" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME"

echo "node=$(node --version)"
"$cli" --version | tee "$work/version.txt"
grep -qx '2\.191\.3' "$work/version.txt"
"$cli" --help > "$work/help.txt" 2> "$work/help.err"
test -s "$work/help.txt"
grep -q '^Usage: codebuddy' "$work/help.txt"
grep -q -- '-p, --print' "$work/help.txt"
echo "LINUX_CODEBUDDY_OFFLINE_PASSED"
