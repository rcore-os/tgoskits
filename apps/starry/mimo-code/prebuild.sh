#!/usr/bin/env bash
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
app_dir="${STARRY_APP_DIR:-$workspace/apps/starry/mimo-code}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
asset_dir="$workspace/target/mimo/assets"
tmp_dir=""

version="0.1.18"
archive="mimocode-linux-x64-baseline-musl.tar.gz"
archive_sha256="57f9d4313bd2dba5e57f9d88fceee64eca9ec9ae2936ea5a2e28562e01f50158"
release_url="https://github.com/XiaomiMiMo/MiMo-Code/releases/download/v${version}/${archive}"
# raw GitHub is unreliable from CN networks; prefer the gh-proxy mirror and
# fall back to the direct URL.
mirror_url="https://gh-proxy.com/${release_url}"

cleanup() {
    if [[ -n "$tmp_dir" ]]; then
        rm -rf "$tmp_dir"
    fi
}
trap cleanup EXIT

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual

    actual="$(sha256sum < "$path")" || return 1
    actual="${actual%% *}"
    if [[ "$actual" != "$expected" ]]; then
        echo "SHA-256 mismatch for $path" >&2
        echo "  expected: $expected" >&2
        echo "  actual:   $actual" >&2
        return 1
    fi
}

fetch_archive() {
    local dest="$1"
    if curl -fsSL --retry 3 --max-time 600 -o "$dest" "$mirror_url"; then
        return 0
    fi
    echo "mirror download failed, falling back to the direct URL" >&2
    curl -fsSL --retry 3 --max-time 600 -o "$dest" "$release_url"
}

install_mimo_assets() {
    mkdir -p "$asset_dir"

    local tarball="$asset_dir/$archive"
    if [[ -f "$tarball" ]] && verify_sha256 "$archive_sha256" "$tarball"; then
        echo "Using verified MiMo Code archive $tarball"
    else
        echo "Downloading MiMo Code v${version} (${archive})"
        tmp_dir="$(mktemp -d "$asset_dir/.prepare.XXXXXX")"
        fetch_archive "$tmp_dir/$archive"
        verify_sha256 "$archive_sha256" "$tmp_dir/$archive"
        mv -fT "$tmp_dir/$archive" "$tarball"
    fi

    if [[ ! -x "$asset_dir/mimo" ]]; then
        tar -xzf "$tarball" -C "$asset_dir"
        chmod 0755 "$asset_dir/mimo"
    fi

    # Best-effort host sanity check: the container may lack the musl loader
    # while the StarryOS guest rootfs ships it, so a skipped check is not fatal.
    if "$asset_dir/mimo" --version >/dev/null 2>&1; then
        "$asset_dir/mimo" --version
    else
        echo "warning: cannot execute mimo on this host; skipping --version sanity check" >&2
    fi

    echo "MiMo Code assets ready in $asset_dir"
}

populate_overlay() {
    if [[ -z "$overlay_dir" ]]; then
        echo "error: STARRY_OVERLAY_DIR is required" >&2
        exit 1
    fi

    local mimo_bin="$asset_dir/mimo"
    if [[ ! -x "$mimo_bin" ]]; then
        echo "error: mimo assets are missing after asset preparation" >&2
        exit 1
    fi

    install -Dm0755 "$mimo_bin" "$overlay_dir/usr/local/bin/mimo"

    install -Dm0755 /dev/stdin "$overlay_dir/usr/local/bin/mimo-offline-smoke.sh" <<'SMOKEEOF'
#!/bin/sh
set -e

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin

rm -rf /tmp/mimo-smoke
mkdir -p /tmp/mimo-smoke

mimo --version > /tmp/mimo-smoke/version.txt
cat /tmp/mimo-smoke/version.txt
mimo --help > /tmp/mimo-smoke/help.txt 2>&1 || true
grep -F "0.1.18" /tmp/mimo-smoke/version.txt
grep -F "Commands:" /tmp/mimo-smoke/help.txt
echo "STARRY_MIMO_OFFLINE_HELP_OK"
SMOKEEOF
}

main() {
    if [[ "${1:-}" == --verify-assets ]]; then
        verify_sha256 "$archive_sha256" "$2/$archive"
        return
    fi

    if [[ -z "$overlay_dir" ]]; then
        echo "error: STARRY_OVERLAY_DIR is required" >&2
        exit 1
    fi

    install_mimo_assets
    populate_overlay
}

main "$@"
