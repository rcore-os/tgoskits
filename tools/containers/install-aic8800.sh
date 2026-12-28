#!/usr/bin/env bash
# Use one archive to install the exact blobs pinned by the driver.
set -euo pipefail
manifest=$(realpath "$1")
mkdir -p "$AIC8800_FIRMWARE_DIR"
cd "$AIC8800_FIRMWARE_DIR"
archive=$(mktemp)
trap 'rm -f "$archive"' EXIT
{
    read -r marker base
    [[ $marker == '#' && $base =~ ^https://raw\.githubusercontent\.com/([^/]+/[^/]+)/([0-9a-f]{40})$ ]]
    repo=${BASH_REMATCH[1]}
    commit=${BASH_REMATCH[2]}
    curl -fsSL --retry 4 --connect-timeout 20 --max-time 180 \
        "https://codeload.github.com/$repo/tar.gz/$commit" -o "$archive"
    while read -r sha path; do
        name=${path##*/}
        [[ $sha =~ ^[0-9a-f]{64}$ && $name == *.bin && ! -e "$name" ]]
        tar -xOzf "$archive" "${repo##*/}-$commit/$path" > "$name"
        printf '%s  %s\n' "$sha" "$name"
    done
} < "$manifest" > SHA256SUMS
sha256sum --strict -c SHA256SUMS
