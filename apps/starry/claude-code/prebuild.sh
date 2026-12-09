#!/usr/bin/env bash
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
asset_dir="$workspace/target/claude-code/assets"
package="@anthropic-ai/claude-code-linux-x64-musl@2.1.337"
claude_sha256="cd423eaa2cbb6d52e20439213bb2c8828676bd4caad652f824b8b931f157470e"
npm_registry="${NPM_REGISTRY:-}"

if [[ -z "$overlay_dir" ]]; then
    echo "error: STARRY_OVERLAY_DIR is required" >&2
    exit 1
fi

ensure_host_packages() {
    local missing=()

    command -v npm >/dev/null 2>&1 || missing+=(npm)
    command -v tar >/dev/null 2>&1 || missing+=(tar)
    command -v sha256sum >/dev/null 2>&1 || missing+=(coreutils)
    command -v install >/dev/null 2>&1 || missing+=(coreutils)

    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi

    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi

    if ! command -v apt-get >/dev/null 2>&1; then
        echo "error: missing required host packages and apt-get is unavailable: ${missing[*]}" >&2
        exit 1
    fi

    if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
        echo "error: missing required host packages: ${missing[*]}" >&2
        echo "error: install them first with: sudo apt-get install -y --no-install-recommends ${missing[*]}" >&2
        exit 1
    fi

    echo "installing missing host packages: ${missing[*]}"
    apt-get update
    apt-get install -y --no-install-recommends "${missing[@]}"
}

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual
    actual="$(sha256sum "$path" | awk '{print $1}')"
    [[ "$actual" == "$expected" ]]
}

ensure_claude_asset() {
    ensure_host_packages
    mkdir -p "$asset_dir"

    local claude_bin="$asset_dir/claude"
    if [[ -x "$claude_bin" ]] && verify_sha256 "$claude_sha256" "$claude_bin"; then
        echo "Using cached Claude Code binary: $claude_bin"
        return 0
    fi

    local tmp_dir
    tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-claude-assets.XXXXXX")"
    trap 'rm -rf "$tmp_dir"' RETURN

    local npm_args=(pack "$package" --pack-destination "$tmp_dir" --silent)
    if [[ -n "$npm_registry" ]]; then
        npm_args+=(--registry "$npm_registry")
    fi

    echo "Preparing Claude Code asset from npm package $package"
    local tarball
    tarball="$(npm "${npm_args[@]}" | tail -n 1)"
    tar -xzf "$tmp_dir/$tarball" -C "$tmp_dir"

    local src="$tmp_dir/package/claude"
    if [[ ! -f "$src" ]]; then
        echo "error: expected claude binary missing from $package" >&2
        exit 1
    fi

    install -m 0755 "$src" "$claude_bin"
    if ! verify_sha256 "$claude_sha256" "$claude_bin"; then
        echo "error: SHA-256 mismatch for $claude_bin" >&2
        exit 1
    fi
}

populate_overlay() {
    install -Dm0755 "$asset_dir/claude" "$overlay_dir/usr/local/bin/claude"
    install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/claude-offline-smoke.sh" << 'SMOKEEOF'
#!/bin/sh
set -e

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1

rm -rf /tmp/claude-smoke
mkdir -p /tmp/claude-smoke

echo "=== Running claude --version ==="
if ! claude --version > /tmp/claude-smoke/version.txt 2>&1; then
    echo "claude --version failed (rc=$?):"
    cat /tmp/claude-smoke/version.txt || true
    echo "STARRY_CLAUDE_OFFLINE_FAILED"
    exit 1
fi
cat /tmp/claude-smoke/version.txt

echo "=== Running claude --help ==="
if ! claude --help > /tmp/claude-smoke/help.txt 2>&1; then
    echo "claude --help failed (rc=$?):"
    cat /tmp/claude-smoke/help.txt || true
    echo "STARRY_CLAUDE_OFFLINE_FAILED"
    exit 1
fi
head -n 20 /tmp/claude-smoke/help.txt

grep -qF "2.1.337 (Claude Code)" /tmp/claude-smoke/version.txt
grep -qF "Usage: claude" /tmp/claude-smoke/help.txt
grep -qF -- "--print" /tmp/claude-smoke/help.txt
echo "STARRY_CLAUDE_OFFLINE_PASSED"
SMOKEEOF
}

ensure_claude_asset
populate_overlay
