#!/usr/bin/env bash
set -euo pipefail
assets=${OPENCODE_ASSETS:-$STARRY_WORKSPACE/target/opencode/assets}
archive=opencode-linux-x64-baseline-musl.tar.gz
digest=bc6b0d702163d859161ee8e43ea3f16d1bd43b305ac7ce17742eb01ba72489f3
mkdir -p "$assets"
if [[ ! -f "$assets/$archive" ]]; then
    part=$(mktemp "$assets/download.XXXXXX")
    trap 'rm -f "$part"' EXIT
    curl --fail --location --retry 2 -o "$part" "https://github.com/anomalyco/opencode/releases/download/v1.19.6/$archive"
    echo "$digest  $part" | sha256sum -c -
    mv "$part" "$assets/$archive"
fi
echo "$digest  $assets/$archive" | sha256sum -c -
bin_dir="$STARRY_OVERLAY_DIR/usr/local/bin"
mkdir -p "$bin_dir"
tar -xzf "$assets/$archive" -C "$bin_dir" opencode
if [[ -d "$assets/tools" ]]; then
    mkdir -p "$STARRY_OVERLAY_DIR/opt/opencode"
    cp -rL "$assets/tools/." "$STARRY_OVERLAY_DIR/opt/opencode/"
fi
install -Dm0755 "$STARRY_APP_DIR/guest.sh" "$STARRY_OVERLAY_DIR/usr/bin/opencode-check"
mkdir -p "$STARRY_OVERLAY_DIR/etc"
printf '%s\n' "${OPENCODE_CASE:-offline}" > "$STARRY_OVERLAY_DIR/etc/opencode-case"
