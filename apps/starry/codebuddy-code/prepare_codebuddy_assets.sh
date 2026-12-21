#!/usr/bin/env bash
# Stage the pinned CodeBuddy Code npm package into target/codebuddy/install.
# The guest prebuild copies this tree into the rootfs overlay.
set -euo pipefail

workspace="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
version="2.191.3"
package="@tencent-ai/codebuddy-code@$version"
tarball_sha256="23cb5ba57eb1a99255760ac6d0d94cb5edba422fd123b02bc4e1f24252dd6bb1"
asset_root="${CODEBUDDY_ASSET_ROOT:-$workspace/target/codebuddy}"
install_dir="${CODEBUDDY_INSTALL_DIR:-$asset_root/install}"

verify_sha256() {
    local expected="$1" path="$2" actual
    actual="$(sha256sum "$path" | awk '{print $1}')"
    if [[ "$actual" != "$expected" ]]; then
        echo "error: SHA-256 mismatch for $path" >&2
        echo "  expected: $expected" >&2
        echo "  actual:   $actual" >&2
        exit 1
    fi
}

package_version() {
    local pkg="$install_dir/node_modules/@tencent-ai/codebuddy-code/package.json"
    [[ -f "$pkg" ]] || return 1
    sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' "$pkg" | head -1
}

if [[ "$(package_version 2>/dev/null || true)" == "$version" ]] &&
    [[ -x "$install_dir/node_modules/@tencent-ai/codebuddy-code/bin/codebuddy" ]]; then
    echo "Using existing CodeBuddy $version install at $install_dir"
    exit 0
fi

command -v npm >/dev/null 2>&1 || {
    echo "error: npm is required to prepare CodeBuddy assets" >&2
    exit 1
}

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/codebuddy-assets.XXXXXX")"
trap 'rm -rf "$tmp_dir"' EXIT

if [[ -n "${CODEBUDDY_PACKAGE_TGZ:-}" ]]; then
    tgz="$CODEBUDDY_PACKAGE_TGZ"
    [[ -f "$tgz" ]] || { echo "error: tarball not found: $tgz" >&2; exit 1; }
else
    echo "Preparing CodeBuddy CLI assets from npm package $package"
    pack_output="$(npm pack "$package" --pack-destination "$tmp_dir" --silent)"
    tgz="$tmp_dir/$(printf '%s\n' "$pack_output" | tail -n 1)"
fi
verify_sha256 "$tarball_sha256" "$tgz"

mkdir -p "$install_dir"
npm install --prefix "$install_dir" --no-save --no-audit --no-fund \
    --ignore-scripts --omit=optional "$tgz"

actual="$(package_version 2>/dev/null || true)"
[[ "$actual" == "$version" ]] || {
    echo "error: installed CodeBuddy version '$actual', expected $version" >&2
    exit 1
}
echo "CodeBuddy $version assets ready in $install_dir"
