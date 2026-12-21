#!/usr/bin/env bash
set -euo pipefail

: "${STARRY_WORKSPACE:?Run via cargo xtask starry app qemu}"
: "${STARRY_OVERLAY_DIR:?Missing StarryOS overlay directory}"
if [[ "${STARRY_ARCH:-}" != x86_64 ]]; then
    echo "Qoder CLI Level 1 requires an x86_64 guest" >&2
    exit 1
fi

archive="$STARRY_WORKSPACE/target/qoder-cli/assets/qodercli-linux-x64-musl.tar.gz"
if [[ ! -f "$archive" ]]; then
    printf 'Missing %s. See apps/starry/qoder-cli/README.md for asset setup.\n' "$archive" >&2
    exit 1
fi

sha256=fa4cd64f67d7a6f5c26033a0db8c8bfda226491badca21f6b9c4c34e6ab24c3b
printf '%s  %s\n' "$sha256" "$archive" | sha256sum -c -
bin="$STARRY_OVERLAY_DIR/usr/local/bin/qodercli"
mkdir -p "$(dirname "$bin")"
tar -xOzf "$archive" ./qodercli > "$bin"
chmod 0755 "$bin"
install -Dm0755 "$(dirname "${BASH_SOURCE[0]}")/qoder-level1.sh" \
    "$STARRY_OVERLAY_DIR/usr/bin/qoder-level1.sh"
