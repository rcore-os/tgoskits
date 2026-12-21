#!/usr/bin/env bash
# Provision a pinned CodeBuddy Code CLI and Node.js runtime into the StarryOS
# app overlay. The CLI package itself is host architecture independent; the
# guest runtime is the Alpine musl Node.js closure from node-lang.
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
app_dir="${STARRY_APP_DIR:-$workspace/apps/starry/codebuddy-code}"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
base_rootfs="${STARRY_ROOTFS:?prebuild: STARRY_ROOTFS required}"
staging_root="${STARRY_STAGING_ROOT:?prebuild: STARRY_STAGING_ROOT required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"

codebuddy_version="2.191.3"
asset_root="${CODEBUDDY_ASSET_ROOT:-$workspace/target/codebuddy}"
install_dir="${CODEBUDDY_INSTALL_DIR:-$asset_root/install}"
node_major="24"
alpine_branch="v3.23"

default_cache="$workspace/download/nodejs-apks"
apk_cache="${NODE_APK_CACHE:-$default_cache}"
node_apks=(
    musl libgcc "libstdc++" zlib zstd-libs brotli-libs c-ares nghttp2-libs
    ada-libs simdjson simdutf sqlite-libs libcrypto3 libssl3 ca-certificates
    icu-libs icu-data-full nodejs
)

shell_quote() {
    local value="$1"
    printf "'%s'" "${value//\'/\'\\\'\'}"
}

case "$arch" in
    x86_64) qemu_runner_candidates="qemu-x86_64-static qemu-x86_64" ;;
    aarch64) qemu_runner_candidates="qemu-aarch64-static qemu-aarch64" ;;
    riscv64) qemu_runner_candidates="qemu-riscv64-static qemu-riscv64" ;;
    loongarch64) qemu_runner_candidates="qemu-loongarch64-static qemu-loongarch64" ;;
    *) echo "prebuild: unsupported arch: $arch" >&2; exit 1 ;;
esac

find_qemu_runner() {
    local candidate
    for candidate in $qemu_runner_candidates; do
        if command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
    done
    echo "prebuild: missing qemu-user runner for arch $arch: $qemu_runner_candidates" >&2
    exit 1
}

ensure_host_tools() {
    local missing=()
    command -v debugfs >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v readelf >/dev/null 2>&1 || missing+=(binutils)
    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "error: missing host packages: ${missing[*]}" >&2
        exit 1
    fi
}

extract_base_rootfs() {
    rm -rf "$staging_root"; mkdir -p "$staging_root"
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null 2>&1
    [[ -x "$staging_root/sbin/apk" ]] || { echo "prebuild: base rootfs has no apk" >&2; exit 2; }
}

node_offline_ready() {
    local dir="$apk_cache/$arch" pkg f
    [[ -d "$dir" ]] || return 1
    for pkg in "${node_apks[@]}"; do
        f="$(ls "$dir/${pkg}"-[0-9]*.apk 2>/dev/null | head -1 || true)"
        [[ -n "$f" ]] || return 1
    done
    return 0
}

install_node_offline() {
    local dir="$apk_cache/$arch" pkg f
    for pkg in "${node_apks[@]}"; do
        f="$(ls "$dir/${pkg}"-[0-9]*.apk 2>/dev/null | head -1 || true)"
        [[ -n "$f" ]] || { echo "prebuild: offline apk missing for '$pkg' in $dir" >&2; exit 3; }
        tar -xzf "$f" -C "$staging_root" \
            --exclude='.PKGINFO' --exclude='.SIGN.*' --exclude='.pre-install' \
            --exclude='.post-install' --exclude='.trigger' 2>/dev/null || true
    done
    echo "prebuild: provisioned nodejs offline from ${#node_apks[@]} apks"
}

install_node() {
    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true
    local repo="https://dl-cdn.alpinelinux.org/alpine"
    printf '%s/%s/main\n%s/%s/community\n' "$repo" "$alpine_branch" "$repo" "$alpine_branch" \
        > "$staging_root/etc/apk/repositories"
    echo "prebuild: apk add nodejs icu-data-full from Alpine $alpine_branch"
    if QEMU_LD_PREFIX="$staging_root" \
       LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
        "$qemu_runner" -L "$staging_root" \
            "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$staging_root/etc/apk/repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --update-cache --no-progress --no-scripts \
            add nodejs icu-data-full
    then
        echo "prebuild: provisioned nodejs via network apk"
    else
        echo "prebuild: network apk failed; using offline cache $apk_cache/$arch"
        install_node_offline
    fi
}

verify_node() {
    local loader="$staging_root/lib/ld-musl-${arch}.so.1" nodever
    [[ -x "$staging_root/usr/bin/node" ]] || { echo "prebuild: no /usr/bin/node" >&2; exit 4; }
    if [[ "$(uname -m)" = "$arch" && -x "$loader" ]]; then
        nodever="$("$loader" --library-path "$staging_root/lib:$staging_root/usr/lib" \
            "$staging_root/usr/bin/node" -p 'process.versions.node')"
    else
        nodever="$(QEMU_LD_PREFIX="$staging_root" "$qemu_runner" -L "$staging_root" \
            "$staging_root/usr/bin/node" --jitless -p 'process.versions.node')"
    fi
    case "$nodever" in
        "$node_major".*) echo "prebuild: provisioned node v$nodever" ;;
        *) echo "prebuild: need Node $node_major but got '$nodever'" >&2; exit 5 ;;
    esac
}

copy_to_overlay() {
    local src="$staging_root$1" dst="$overlay_dir$1"
    [[ -e "$src" ]] || { echo "prebuild: missing $1 after install" >&2; exit 6; }
    [[ -L "$src" ]] && src="$(readlink -f "$src")"
    install -Dm"$2" "$src" "$dst"
}

copy_so_closure() {
    local pending=("$@") seen=" " gp lib d
    while [[ ${#pending[@]} -gt 0 ]]; do
        gp="${pending[0]}"; pending=("${pending[@]:1}")
        [[ "$seen" == *" $gp "* ]] && continue
        seen+="$gp "
        while IFS= read -r lib; do
            for d in lib usr/lib usr/local/lib; do
                if [[ -e "$staging_root/$d/$lib" ]]; then
                    copy_to_overlay "/$d/$lib" 0644
                    pending+=("/$d/$lib")
                    break
                fi
            done
        done < <(readelf -d "$staging_root$gp" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')
    done
}

populate_node_overlay() {
    copy_to_overlay /usr/bin/node 0755
    copy_so_closure /usr/bin/node

    local interp real
    interp="$(readelf -l "$staging_root/usr/bin/node" 2>/dev/null \
        | sed -n 's/.*program interpreter: \(.*\)\]/\1/p' | tr -d ' ')"
    if [[ -n "$interp" && -e "$staging_root$interp" ]]; then
        real="$interp"
        [[ -L "$staging_root$interp" ]] && real="$(readlink -f "$staging_root$interp")" \
            && real="${real#$staging_root}"
        install -Dm0755 "$staging_root$real" "$overlay_dir$interp"
    fi

    if [[ -d "$staging_root/usr/share/icu" ]]; then
        mkdir -p "$overlay_dir/usr/share/icu"
        cp -a "$staging_root/usr/share/icu/." "$overlay_dir/usr/share/icu/"
    fi
    if [[ -f "$staging_root/etc/ld-musl-${arch}.path" ]]; then
        install -Dm0644 "$staging_root/etc/ld-musl-${arch}.path" \
            "$overlay_dir/etc/ld-musl-${arch}.path"
    else
        mkdir -p "$overlay_dir/etc"
        printf '/lib\n/usr/lib\n/usr/local/lib\n' > "$overlay_dir/etc/ld-musl-${arch}.path"
    fi
}

install_codebuddy_overlay() {
    local pkg="$install_dir/node_modules/@tencent-ai/codebuddy-code"
    [[ -f "$pkg/package.json" ]] || {
        echo "prebuild: CodeBuddy install missing at $install_dir" >&2
        echo "prebuild: run apps/starry/codebuddy-code/prepare_codebuddy_assets.sh first" >&2
        exit 7
    }
    local actual
    actual="$(sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' "$pkg/package.json" | head -1)"
    [[ "$actual" = "$codebuddy_version" ]] || {
        echo "prebuild: need CodeBuddy $codebuddy_version, found '$actual'" >&2
        exit 7
    }

    mkdir -p "$overlay_dir/opt/codebuddy"
    rm -rf "$overlay_dir/opt/codebuddy/node_modules"
    cp -a "$install_dir/node_modules" "$overlay_dir/opt/codebuddy/node_modules"

    install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/codebuddy" <<'EOF'
#!/bin/sh
export PATH=/usr/bin:/bin:/sbin:/usr/sbin:/usr/local/bin
exec /usr/bin/node /opt/codebuddy/node_modules/@tencent-ai/codebuddy-code/bin/codebuddy "$@"
EOF

    install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/codebuddy-offline-smoke.sh" <<'EOF'
#!/bin/sh
set -eu

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/bin:/bin:/sbin:/usr/sbin:/usr/local/bin
export CODEBUDDY_CONFIG_DIR=/tmp/codebuddy-smoke/config
export XDG_CONFIG_HOME=/tmp/codebuddy-smoke/xdg-config
export XDG_CACHE_HOME=/tmp/codebuddy-smoke/xdg-cache
export XDG_DATA_HOME=/tmp/codebuddy-smoke/xdg-data
export CODEBUDDY_CODE_ENABLE_TELEMETRY=0
export CODEBUDDY_DISABLE_TRACE_COLLECTOR=1
export CODEBUDDY_REMOTE_CONFIG_DISABLED=1
export CODEBUDDY_DISABLE_AUTO_MEMORY=1
export CODEBUDDY_BASE_URL=http://127.0.0.1:9
export HTTP_PROXY=http://127.0.0.1:9
export HTTPS_PROXY=http://127.0.0.1:9
export ALL_PROXY=http://127.0.0.1:9
export http_proxy=http://127.0.0.1:9
export https_proxy=http://127.0.0.1:9
export all_proxy=http://127.0.0.1:9

rm -rf /tmp/codebuddy-smoke
mkdir -p "$CODEBUDDY_CONFIG_DIR" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME"

node --version | tee /tmp/codebuddy-smoke/node-version.txt
grep -q '^v24\.' /tmp/codebuddy-smoke/node-version.txt

codebuddy --version | tee /tmp/codebuddy-smoke/codebuddy-version.txt
grep -qx '2\.191\.3' /tmp/codebuddy-smoke/codebuddy-version.txt

codebuddy --help > /tmp/codebuddy-smoke/help.txt 2> /tmp/codebuddy-smoke/help.err
test -s /tmp/codebuddy-smoke/help.txt
grep -q '^Usage: codebuddy' /tmp/codebuddy-smoke/help.txt
grep -q -- '-p, --print' /tmp/codebuddy-smoke/help.txt
echo "STARRY_CODEBUDDY_NODE_OK"
echo "STARRY_CODEBUDDY_VERSION_OK"
echo "STARRY_CODEBUDDY_HELP_OK"
echo "STARRY_CODEBUDDY_OFFLINE_PASSED"
EOF

    if [[ -n "${CODEBUDDY_TEST_API_BASE:-}" ]]; then
        install -Dm0755 "$app_dir/tests/noninteractive.sh" \
            "$overlay_dir/usr/libexec/codebuddy-code/noninteractive.sh"
        mkdir -p "$overlay_dir/etc"
        {
            printf 'export CODEBUDDY_TEST_API_BASE=%s\n' "$(shell_quote "$CODEBUDDY_TEST_API_BASE")"
        } > "$overlay_dir/etc/codebuddy-test-env"
    fi
    if [[ "${CODEBUDDY_TEST_TUI:-0}" = "1" ]]; then
        if [[ "$arch" != "x86_64" ]]; then
            echo "prebuild: TUI driver currently supports only x86_64" >&2
            exit 8
        fi
        local tui_cc
        tui_cc="$(command -v x86_64-linux-musl-gcc || true)"
        if [[ -z "$tui_cc" ]]; then
            echo "prebuild: x86_64-linux-musl-gcc is required for the TUI driver" >&2
            exit 8
        fi
        mkdir -p "$overlay_dir/usr/libexec/codebuddy-code"
        "$tui_cc" -static -O2 -Wall -Wextra -Werror \
            "$app_dir/tests/tui.c" \
            -o "$overlay_dir/usr/libexec/codebuddy-code/tui-drive"
        install -Dm0755 "$app_dir/tests/tui.sh" \
            "$overlay_dir/usr/libexec/codebuddy-code/tui.sh"
    fi
}

ensure_host_tools
qemu_runner="$(find_qemu_runner)"
if node_offline_ready; then
    rm -rf "$staging_root"
    mkdir -p "$staging_root"
    install_node_offline
else
    extract_base_rootfs
    install_node
fi
verify_node
populate_node_overlay
install_codebuddy_overlay
echo "prebuild: staged CodeBuddy $codebuddy_version and Node $node_major into $overlay_dir"
