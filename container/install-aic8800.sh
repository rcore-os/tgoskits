#!/usr/bin/env bash
# Fetch the driver's pinned files only during image creation.
set -euo pipefail
manifest=$1
mkdir -p "$AIC8800_FIRMWARE_DIR"
cd "$AIC8800_FIRMWARE_DIR"
{
    read -r marker base
    [[ $marker == '#' && $base == https://raw.githubusercontent.com/* ]]
    while read -r sha path; do
        name=${path##*/}
        [[ $sha =~ ^[0-9a-f]{64}$ && $name == *.bin && ! -e "$name" ]]
        curl -fsSL --retry 4 --connect-timeout 20 --max-time 180 "$base/$path" -o "$name"
        printf '%s  %s\n' "$sha" "$name"
    done
} < "$manifest" > SHA256SUMS
sha256sum --strict -c SHA256SUMS
