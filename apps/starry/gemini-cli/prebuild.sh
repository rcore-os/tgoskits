#!/usr/bin/env bash
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
app_dir="${STARRY_APP_DIR:-$workspace/apps/starry/gemini-cli}"
arch="${STARRY_ARCH:-x86_64}"
base_rootfs="${STARRY_ROOTFS:?prebuild: STARRY_ROOTFS required}"
staging_root="${STARRY_STAGING_ROOT:?prebuild: STARRY_STAGING_ROOT required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"

asset_dir="$workspace/target/gemini-cli/assets"
apk_cache_dir="$workspace/target/gemini-cli/apk-cache/v3.23/$arch"

gemini_version="0.73.0"
gemini_package="@google/gemini-cli@${gemini_version}"
gemini_tarball="google-gemini-cli-${gemini_version}.tgz"
gemini_sha256="e0353318f007d18db3f66033f24d918e0b106ee1b19b904388117cfab06194d0"
npm_registry="${NPM_REGISTRY:-}"
alpine_branch="v3.23"

tmp_dir=""
cleanup() {
    if [[ -n "$tmp_dir" && -d "$tmp_dir" ]]; then
        rm -rf "$tmp_dir"
    fi
}
trap cleanup EXIT INT TERM

if [[ "$(uname -s)" != "Linux" ]]; then
    echo "error: apps/starry/gemini-cli/prebuild.sh requires a Linux host (got $(uname -s))" >&2
    exit 1
fi

if [[ "$arch" != "x86_64" ]]; then
    echo "error: apps/starry/gemini-cli currently supports x86_64 only (got $arch)" >&2
    exit 1
fi

ensure_host_tools() {
    local missing=()
    command -v debugfs   >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v readelf   >/dev/null 2>&1 || missing+=(binutils)
    command -v npm       >/dev/null 2>&1 || missing+=(npm)
    command -v tar       >/dev/null 2>&1 || missing+=(tar)
    command -v sha256sum >/dev/null 2>&1 || missing+=(coreutils)
    command -v install   >/dev/null 2>&1 || missing+=(coreutils)

    if [[ ${#missing[@]} -eq 0 ]]; then
        return 0
    fi

    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi

    if ! command -v apt-get >/dev/null 2>&1; then
        echo "error: missing required host packages and apt-get is unavailable: ${missing[*]}" >&2
        exit 1
    fi

    if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
        echo "error: missing required host packages: ${missing[*]}" >&2
        echo "error: install them first with: sudo apt-get install -y --no-install-recommends ${missing[*]}" >&2
        exit 1
    fi

    echo "installing missing host packages: ${missing[*]}"
    apt-get update
    apt-get install -y --no-install-recommends "${missing[@]}"
}

find_qemu_runner() {
    local candidate
    for candidate in qemu-x86_64-static qemu-x86_64; do
        if command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
    done
    return 1
}

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual
    actual="$(sha256sum "$path" | awk '{print $1}')"
    [[ "$actual" == "$expected" ]]
}

ensure_gemini_asset() {
    mkdir -p "$asset_dir"
    local dest="$asset_dir/$gemini_tarball"
    if [[ -f "$dest" ]] && verify_sha256 "$gemini_sha256" "$dest"; then
        echo "Using cached Gemini CLI tarball: $dest"
        return 0
    fi

    tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-gemini-assets.XXXXXX")"

    local registries=()
    if [[ -n "$npm_registry" ]]; then
        registries+=("$npm_registry")
    else
        registries+=("https://registry.npmjs.org" "https://registry.npmmirror.com")
    fi

    local reg packed=""
    for reg in "${registries[@]}"; do
        echo "Downloading $gemini_package from $reg..."
        if packed="$(npm pack "$gemini_package" --registry "$reg" --pack-destination "$tmp_dir" --silent 2>/dev/null | tail -n 1)" \
            && [[ -n "$packed" && -f "$tmp_dir/$packed" ]]; then
            if verify_sha256 "$gemini_sha256" "$tmp_dir/$packed"; then
                mv "$tmp_dir/$packed" "$dest"
                rm -rf "$tmp_dir"
                tmp_dir=""
                return 0
            fi
            echo "warning: SHA-256 mismatch for $tmp_dir/$packed from $reg" >&2
            rm -f "$tmp_dir/$packed"
        fi
    done

    echo "error: failed to download verified $gemini_package" >&2
    exit 1
}

extract_base_rootfs() {
    rm -rf "$staging_root"
    mkdir -p "$staging_root"
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null 2>&1
    [[ -x "$staging_root/sbin/apk" ]] || { echo "error: base rootfs has no /sbin/apk" >&2; exit 2; }
}

run_staged_bin() {
    local bin="$1"
    shift
    local loader="$staging_root/lib/ld-musl-${arch}.so.1"
    if [[ "$(uname -m)" == "$arch" && -x "$loader" ]]; then
        "$loader" --library-path "$staging_root/lib:$staging_root/usr/lib" "$bin" "$@"
    else
        local runner
        runner="$(find_qemu_runner)" || {
            echo "error: missing qemu-x86_64-static/qemu-x86_64 for cross-arch staging" >&2
            exit 1
        }
        QEMU_LD_PREFIX="$staging_root" \
        LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
            "$runner" -L "$staging_root" "$bin" "$@"
    fi
}

install_runtime_packages() {
    mkdir -p "$apk_cache_dir"
    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true

    local pkgs=(nodejs icu-data-full bash ripgrep curl)
    local mirrors=()
    if [[ -n "${ALPINE_MIRROR:-}" ]]; then
        mirrors+=("$ALPINE_MIRROR")
    else
        mirrors+=("https://dl-cdn.alpinelinux.org/alpine" "https://mirrors.aliyun.com/alpine")
    fi

    # Try offline local cache first if populated.
    if compgen -G "$apk_cache_dir/*.apk" >/dev/null 2>&1; then
        printf '%s/%s/main\n%s/%s/community\n' "${mirrors[0]}" "$alpine_branch" "${mirrors[0]}" "$alpine_branch" \
            > "$staging_root/etc/apk/repositories"
        if run_staged_bin "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$staging_root/etc/apk/repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --cache-dir "$apk_cache_dir" \
            --no-network --no-progress --no-scripts \
            add "${pkgs[@]}" >/dev/null 2>&1; then
            echo "Provisioned runtime packages (${pkgs[*]}) from local apk cache"
            return 0
        fi
    fi

    local mirror
    for mirror in "${mirrors[@]}"; do
        printf '%s/%s/main\n%s/%s/community\n' "$mirror" "$alpine_branch" "$mirror" "$alpine_branch" \
            > "$staging_root/etc/apk/repositories"
        echo "Installing Alpine $alpine_branch packages (${pkgs[*]}) from $mirror..."
        if run_staged_bin "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$staging_root/etc/apk/repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --cache-dir "$apk_cache_dir" \
            --update-cache --no-progress --no-scripts \
            add "${pkgs[@]}"; then
            return 0
        fi
    done

    echo "error: failed to install Alpine runtime packages (${pkgs[*]})" >&2
    exit 1
}

verify_node() {
    [[ -x "$staging_root/usr/bin/node" ]] || { echo "error: /usr/bin/node missing after apk add" >&2; exit 3; }
    local nodever
    if [[ "$(uname -m)" == "$arch" ]]; then
        nodever="$(run_staged_bin "$staging_root/usr/bin/node" -p 'process.versions.node')"
    else
        nodever="$(run_staged_bin "$staging_root/usr/bin/node" --jitless -p 'process.versions.node')"
    fi
    local major="${nodever%%.*}"
    if [[ ! "$major" =~ ^[0-9]+$ || "$major" -lt 20 ]]; then
        echo "error: Gemini CLI requires Node.js >= 20 (got '$nodever')" >&2
        exit 3
    fi
    echo "Verified staged Node.js v$nodever"
}

copy_to_overlay() {
    local guest_path="$1"
    local mode="$2"
    local src="$staging_root$guest_path"
    local dst="$overlay_dir$guest_path"
    [[ -e "$src" ]] || { echo "error: missing $guest_path in staging root" >&2; exit 4; }
    if [[ -L "$src" ]]; then
        src="$(readlink -f "$src")"
    fi
    install -Dm"$mode" "$src" "$dst"
}

copy_so_closure() {
    local pending=("$@")
    local seen=" "
    local gp lib d
    while [[ ${#pending[@]} -gt 0 ]]; do
        gp="${pending[0]}"
        pending=("${pending[@]:1}")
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
        done < <(LC_ALL=C readelf -d "$staging_root$gp" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')
    done
}

populate_overlay() {
    local bins=(/usr/bin/node /bin/bash /usr/bin/rg /usr/bin/curl)
    local b
    for b in "${bins[@]}"; do
        copy_to_overlay "$b" 0755
    done
    copy_so_closure "${bins[@]}"

    local interp
    interp="$(LC_ALL=C readelf -l "$staging_root/usr/bin/node" 2>/dev/null \
        | sed -n 's/.*program interpreter: \(.*\)\]/\1/p' | tr -d ' ')"
    if [[ -n "$interp" && -e "$staging_root$interp" ]]; then
        local real="$interp"
        if [[ -L "$staging_root$interp" ]]; then
            real="$(readlink -f "$staging_root$interp")"
            real="${real#$staging_root}"
        fi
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

    # Extract @google/gemini-cli bundle into /usr/local/lib/gemini-cli
    local gemini_root="$overlay_dir/usr/local/lib/gemini-cli"
    rm -rf "$gemini_root"
    mkdir -p "$gemini_root"
    tar -xzf "$asset_dir/$gemini_tarball" -C "$gemini_root" --strip-components=1
    [[ -f "$gemini_root/bundle/gemini.js" ]] || {
        echo "error: expected bundle/gemini.js missing from $gemini_tarball" >&2
        exit 5
    }

    install -Dm0755 /dev/stdin "$overlay_dir/usr/local/bin/gemini" << 'WRAPEOF'
#!/bin/sh
exec /usr/bin/node /usr/local/lib/gemini-cli/bundle/gemini.js "$@"
WRAPEOF

    install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/gemini-cli-offline-smoke.sh" << 'SMOKEEOF'
#!/bin/sh
set -e

export HOME=/tmp/gemini-home
export USER=root
export SHELL=/bin/bash
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export GEMINI_CLI_NO_RELAUNCH=1
export NO_UPDATE_NOTIFIER=1
export DO_NOT_TRACK=1

rm -rf /tmp/gemini-smoke "$HOME"
mkdir -p /tmp/gemini-smoke "$HOME"

fail() {
    echo "FAIL: $1"
    echo "STARRY_GEMINI_CLI_L1_FAILED"
    exit 1
}

echo "=== Check runtime tools ==="
node --version || fail "node --version failed"
bash -lc 'echo BASH_READY' | grep -qF "BASH_READY" || fail "bash probe failed"
rg --version | head -n 1 || fail "rg probe failed"
curl --version | head -n 1 || fail "curl probe failed"
git --version || fail "git probe failed"

echo "=== Running gemini --version ==="
if ! gemini --version > /tmp/gemini-smoke/version.txt 2>&1; then
    cat /tmp/gemini-smoke/version.txt || true
    fail "gemini --version exited non-zero"
fi
cat /tmp/gemini-smoke/version.txt
grep -qF "0.73.0" /tmp/gemini-smoke/version.txt || fail "unexpected gemini --version output"

echo "=== Running gemini --help ==="
if ! gemini --help > /tmp/gemini-smoke/help.txt 2>&1; then
    cat /tmp/gemini-smoke/help.txt || true
    fail "gemini --help exited non-zero"
fi
head -n 25 /tmp/gemini-smoke/help.txt
grep -qF -- "--prompt" /tmp/gemini-smoke/help.txt || fail "gemini --help missing --prompt"

echo "STARRY_GEMINI_CLI_L1_PASSED"
SMOKEEOF
}

ensure_host_tools
ensure_gemini_asset
extract_base_rootfs
install_runtime_packages
verify_node
populate_overlay
