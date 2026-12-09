#!/usr/bin/env bash
set -euo pipefail

: "${STARRY_WORKSPACE:?run through cargo xtask starry app qemu}"
: "${STARRY_OVERLAY_DIR:?run through cargo xtask starry app qemu}"
if [[ "${STARRY_ARCH:-}" != x86_64 ]]; then
    echo 'error: oh-my-pi requires an x86_64 StarryOS guest' >&2
    exit 1
fi

version=v19.4.9
asset=omp-linux-musl-x64
sha256=96730d8be72c5493cedf4446288fb591f27db9cedebb6b5d09000e75b92483da
cache="$STARRY_WORKSPACE/target/oh-my-pi"
binary="$cache/omp-$version-linux-musl-x64"
app_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

verify_asset() {
    local actual
    actual="$(sha256sum < "$1")" || return 1
    [[ "${actual%% *}" == "$sha256" ]]
}

if [[ ! -f "$binary" ]] || ! verify_asset "$binary"; then
    mkdir -p "$cache"
    download="$(mktemp "$cache/.omp.XXXXXX")"
    trap 'rm -f "$download"' EXIT
    echo "Downloading oh-my-pi $version ($asset)"
    curl --fail --silent --show-error --location --retry 2 \
        --output "$download" "https://github.com/can1357/oh-my-pi/releases/download/$version/$asset"
    if ! verify_asset "$download"; then
        echo "error: SHA-256 mismatch for oh-my-pi $version ($asset)" >&2
        exit 1
    fi
    mv -f "$download" "$binary"
fi

install -Dm0755 "$binary" "$STARRY_OVERLAY_DIR/usr/local/bin/omp"
install -Dm0755 "$app_dir/offline-smoke.sh" "$STARRY_OVERLAY_DIR/usr/bin/omp-offline-smoke"
install -Dm0644 /dev/stdin "$STARRY_OVERLAY_DIR/usr/share/oh-my-pi/version" <<< "${version#v}"
