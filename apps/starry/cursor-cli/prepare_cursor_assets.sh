#!/usr/bin/env bash
set -euo pipefail

workspace="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
asset_dir="${CURSOR_CLI_ASSET_DIR:-$workspace/target/cursor-cli/assets}"
version="${CURSOR_CLI_VERSION:-2026.12.23-045d656}"
package_sha256="${CURSOR_CLI_PACKAGE_SHA256:-a3e30342107d18925ec8f0caaddfdaea187ea05b7d8498259c34e3bbb5635094}"
package_url="${CURSOR_CLI_PACKAGE_URL:-https://downloads.cursor.com/lab/${version}/linux/x64/agent-cli-package.tar.gz}"

usage() {
    cat <<EOF
Usage: $0 [--asset-dir DIR]

Download, verify and extract the Cursor CLI linux-x64 package for reuse by
apps/starry/cursor-cli/prebuild.sh.

Environment overrides:
  CURSOR_CLI_VERSION          Release version (default: ${version})
  CURSOR_CLI_PACKAGE_URL      Package URL
  CURSOR_CLI_PACKAGE_SHA256   Expected tarball SHA-256
  CURSOR_CLI_ASSET_DIR        Durable asset directory
EOF
}

while (($#)); do
    case "$1" in
        --asset-dir)
            asset_dir="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: required command not found: $1" >&2
        exit 1
    fi
}

need_cmd curl
need_cmd tar
need_cmd sha256sum
need_cmd mktemp
need_cmd install

package_dir="$asset_dir/package-$version"
marker="$asset_dir/.package-$version.sha256"

if [[ -f "$marker" && -x "$package_dir/cursor-agent" && -f "$package_dir/index.js" ]] &&
    [[ "$(cat "$marker")" == "$package_sha256" ]]; then
    echo "Using verified Cursor CLI $version in $package_dir"
    exit 0
fi

mkdir -p "$asset_dir"
tmp_dir="$(mktemp -d "$asset_dir/.cursor-cli.XXXXXX")"
cleanup() {
    rm -rf "$tmp_dir"
}
trap cleanup EXIT

echo "Downloading Cursor CLI $version"
archive="$tmp_dir/agent-cli-package.tar.gz"
curl -fL --retry 3 --proto '=https' --tlsv1.2 -o "$archive" "$package_url"

actual_sha256="$(sha256sum "$archive" | awk '{print $1}')"
if [[ "$actual_sha256" != "$package_sha256" ]]; then
    echo "error: SHA-256 mismatch for $package_url" >&2
    echo "  expected: $package_sha256" >&2
    echo "  actual:   $actual_sha256" >&2
    exit 1
fi

extract_dir="$tmp_dir/extract"
mkdir -p "$extract_dir"
tar -xzf "$archive" -C "$extract_dir" --strip-components=1

if [[ ! -x "$extract_dir/cursor-agent" || ! -x "$extract_dir/node" || ! -f "$extract_dir/index.js" ]]; then
    echo "error: Cursor CLI package does not contain the expected linux-x64 runtime" >&2
    exit 1
fi

rm -rf "$package_dir"
mv "$extract_dir" "$package_dir"
printf '%s\n' "$package_sha256" > "$marker"

echo "Cursor CLI $version assets ready in $package_dir"
