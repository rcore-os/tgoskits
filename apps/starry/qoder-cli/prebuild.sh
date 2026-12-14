#!/usr/bin/env bash
set -euo pipefail

arch="${STARRY_ARCH:?prebuild: STARRY_ARCH is required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR is required}"
app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"

QODER_VERSION="1.1.111"

for tool in curl sha256sum tar install sed mktemp; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "prebuild: missing host tool: $tool" >&2
        exit 1
    }
done

case "$arch" in
    x86_64)
        qoder_url="https://static.qoder.com.cn/qoder-cli-cn/releases/${QODER_VERSION}/qoderclicn-linux-x64-musl.tar.gz"
        qoder_sha256="a2b8d61beab9171f7ba2093cde6a2a682188d5ee1bd7ef5808bf76397fd37eca"
        ;;
    aarch64)
        qoder_url="https://static.qoder.com.cn/qoder-cli-cn/releases/${QODER_VERSION}/qoderclicn-linux-arm64-musl.tar.gz"
        qoder_sha256="6cf4c96c47230d437a14224c38fa68b922ca205597c2536fc0d8c5489c0fca18"
        ;;
    *) echo "prebuild: unsupported architecture: $arch" >&2; exit 1 ;;
esac

asset_dir="$workspace/target/qoder-cli/assets/${QODER_VERSION}"
tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-qoder-cli.XXXXXX")"

cleanup() {
    rm -rf "$tmp_dir"
}
trap cleanup EXIT INT TERM

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual
    actual="$(sha256sum "$path" | awk '{print $1}')"
    [[ "$actual" = "$expected" ]]
}

# The Qoder CLI is a musl-linked binary that also needs libstdc++.so.6 and
# libgcc_s.so.1; the managed Alpine rootfs already ships both under /usr/lib,
# so only the binary itself is injected here.
prepare_qoder_binary() {
    local cached="$asset_dir/$(basename "$qoder_url")"
    mkdir -p "$asset_dir"
    if [[ -f "$cached" ]] && verify_sha256 "$qoder_sha256" "$cached"; then
        echo "prebuild: reusing cached Qoder CLI $QODER_VERSION ($arch, SHA-256 verified)"
    else
        echo "prebuild: downloading Qoder CLI $QODER_VERSION ($arch)..."
        local tmp_bin="$tmp_dir/qoder.download"
        curl -fsSL --retry 3 --retry-delay 2 "$qoder_url" -o "$tmp_bin"
        if ! verify_sha256 "$qoder_sha256" "$tmp_bin"; then
            echo "prebuild: SHA-256 mismatch for downloaded $qoder_url" >&2
            exit 1
        fi
        mv -f "$tmp_bin" "$cached"
    fi
    local extract_dir="$tmp_dir/qoder-extract"
    mkdir -p "$extract_dir"
    tar -xzf "$cached" -C "$extract_dir"
    [[ -f "$extract_dir/qoderclicn" ]] || {
        echo "prebuild: qoderclicn binary not found in $cached" >&2
        exit 1
    }
    install -Dm0755 "$extract_dir/qoderclicn" "$overlay_dir/usr/local/bin/qoderclicn"
    echo "prebuild: staged Qoder CLI $QODER_VERSION for $arch"
}

write_smoke_script() {
    mkdir -p "$overlay_dir/usr/bin"
    sed "s/@QODER_VERSION@/${QODER_VERSION}/" > "$overlay_dir/usr/bin/qoder-cli-offline-smoke.sh" << 'SMOKE'
#!/bin/sh
set -eu

OK=0
WORK="/tmp/qoder-l1-home"

cleanup() {
    rm -rf "$WORK"
    if [ "$OK" -ne 1 ]; then
        echo "STARRY_QODER_CLI_L1_FAILED"
    fi
}
trap cleanup EXIT INT TERM

mkdir -p "$WORK"
export HOME="$WORK"
export DISABLE_UMID_REPORT=1
export PATH="/usr/local/bin:/usr/bin:/bin:/sbin"

qoder_ver="$(qoderclicn --version)"
echo "L1 qoderclicn --version: $qoder_ver"
test "$qoder_ver" = "@QODER_VERSION@"

qoder_help="$(qoderclicn --help)"
printf '%s\n' "$qoder_help" | grep -q -- "--print"
printf '%s\n' "$qoder_help" | grep -q -- "--permission-mode"

OK=1
echo "STARRY_QODER_CLI_L1_PASSED"
SMOKE
    chmod 0755 "$overlay_dir/usr/bin/qoder-cli-offline-smoke.sh"
}

prepare_qoder_binary
write_smoke_script
echo "prebuild: Qoder CLI $QODER_VERSION offline L1 overlay ready in $overlay_dir"
