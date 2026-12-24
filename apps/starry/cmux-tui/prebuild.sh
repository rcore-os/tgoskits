#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

host_os="$(uname -s)"
host_arch="$(uname -m)"
case "$host_arch" in
    arm64) normalized_host_arch="aarch64" ;;
    amd64) normalized_host_arch="x86_64" ;;
    *) normalized_host_arch="$host_arch" ;;
esac

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
app_dir="${STARRY_APP_DIR:-$workspace/apps/starry/cmux-tui}"
arch="${STARRY_ARCH:-x86_64}"
rootfs_img="${STARRY_ROOTFS:-}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
staging_root="${STARRY_STAGING_ROOT:-}"

CMUX_TUI_VERSION="0.13.4"
case "$arch" in
    x86_64)
        CMUX_TUI_PKG="cmux-tui-linux-x64"
        CMUX_TUI_BIN_SHA256="cd9b45e0ab3b2b9426d7a5ebbe711ca3f27fcebb0325edadba81a7696458d2c5"
        CMUX_TUI_HOOK_SHA256="7b439d5984cff93750258253e1b8309d890a7fc7b171bf787c686cab2e8abf04"
        STAGE_HARNESSES=1
        ;;
    aarch64)
        CMUX_TUI_PKG="cmux-tui-linux-arm64"
        CMUX_TUI_BIN_SHA256="f63fd021ed605b5e88f4e72893dcc62c398116482e7e5556b8accaa0fd79d0b9"
        CMUX_TUI_HOOK_SHA256="bc9b806a46d833daf5c6e07c6547740728b53b2319d607b1498a293b79841ed3"
        STAGE_HARNESSES=0
        ;;
    *)
        echo "error: apps/starry/cmux-tui supports x86_64 and aarch64 (got $arch)" >&2
        exit 1
        ;;
esac
CMUX_TUI_URL="https://registry.npmjs.org/${CMUX_TUI_PKG}/-/${CMUX_TUI_PKG}-${CMUX_TUI_VERSION}.tgz"

# Reuse the exact Claude Code and Codex CLI asset pins and cache paths from
# apps/starry/claude-code and apps/starry/codex-cli on x86_64 (both StarryOS
# harnesses currently ship x86_64 binaries only).
CLAUDE_VERSION="2.1.331"
CLAUDE_URL="https://downloads.claude.ai/claude-code-releases/${CLAUDE_VERSION}/linux-x64-musl/claude"
CLAUDE_SHA256="731c86a34566a159eafcf612ecbf2263f70e46519919dd078a0b6fda0d0241a9"

CODEX_VERSION="0.115.0-linux-x64"
CODEX_URL="https://registry.npmjs.org/@openai/codex/-/codex-${CODEX_VERSION}.tgz"
CODEX_SHA256="440269f35afeb90d38115af844629d98705fb7266fdcd5fe7c040a78ebc75b85"
RG_SHA256="ebeaf56f8a25e102e9419933423738b3a2a613a444fd749d695e15eba53f71f2"

cmux_asset_dir="$workspace/target/cmux-tui/assets/${CMUX_TUI_VERSION}-${arch}"
guest_tools_cache="$workspace/target/cmux-tui/guest-tools/${arch}"
apk_repo_root="$workspace/target/cmux-tui/apk-repo"
claude_asset_dir="$workspace/target/claude-code/assets/${CLAUDE_VERSION}"
codex_asset_dir="$workspace/target/codex/assets"
tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-cmux-tui.XXXXXX")"
own_staging=0
qemu_runner=""
lld_linker=""
declare -A base_lib_sha256=()

cleanup() {
    rm -rf "$tmp_dir"
    if [[ "$own_staging" -eq 1 && -n "$staging_root" ]]; then
        chmod -R u+rwX "$staging_root" 2>/dev/null || true
        rm -rf "$staging_root"
    fi
}
trap cleanup EXIT INT TERM

[[ -n "$overlay_dir" ]] || { echo "error: STARRY_OVERLAY_DIR is required" >&2; exit 1; }

compiler_supports_static_link() {
    local cc_bin="$1"
    local out="$tmp_dir/cc-static-check.$$"
    if printf 'int main(void) { return 0; }\n' | "$cc_bin" -x c - -static -o "$out" >/dev/null 2>&1; then
        rm -f "$out"
        return 0
    fi
    rm -f "$out"
    return 1
}

find_static_c_compiler() {
    local candidate resolved
    local -a candidates=(
        "${arch}-linux-musl-gcc"
        "${arch}-linux-musl-cc"
        "${arch}-unknown-linux-musl-gcc"
        "${arch}-unknown-linux-musl-cc"
        "/opt/${arch}-linux-musl-cross/bin/${arch}-linux-musl-gcc"
        "/opt/${arch}-linux-musl-cross/bin/${arch}-linux-musl-cc"
        "/opt/cross/${arch}-linux-musl-cross/bin/${arch}-linux-musl-gcc"
        "/opt/cross/${arch}-linux-musl-cross/bin/${arch}-linux-musl-cc"
    )
    if [[ "$host_os" = "Linux" && "$normalized_host_arch" = "$arch" ]]; then
        candidates+=("musl-gcc" "gcc")
    fi
    for candidate in "${candidates[@]}"; do
        if resolved="$(command -v "$candidate" 2>/dev/null)" && compiler_supports_static_link "$resolved"; then
            printf '%s\n' "$resolved"
            return 0
        fi
    done
    return 1
}

resolve_lld_linker() {
    if [[ -n "$lld_linker" && -x "$lld_linker" ]]; then
        printf '%s\n' "$lld_linker"
        return 0
    fi
    if command -v ld.lld >/dev/null 2>&1; then
        lld_linker="$(command -v ld.lld)"
        printf '%s\n' "$lld_linker"
        return 0
    fi
    if command -v rust-lld >/dev/null 2>&1; then
        lld_linker="$tmp_dir/ld.lld"
        printf '#!/usr/bin/env bash\nexec %q -flavor gnu "$@"\n' \
            "$(command -v rust-lld)" > "$lld_linker"
        chmod +x "$lld_linker"
        printf '%s\n' "$lld_linker"
        return 0
    fi
    return 1
}

find_qemu_runner() {
    local candidate
    for candidate in "qemu-${arch}-static" "qemu-${arch}"; do
        if command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
    done
    return 1
}

guest_tools_cached() {
    [[ -f "$guest_tools_cache/.closure-v5" \
        && -x "$guest_tools_cache/bin/bash" \
        && -x "$guest_tools_cache/usr/bin/curl" \
        && -x "$guest_tools_cache/usr/sbin/dropbear" \
        && -x "$guest_tools_cache/usr/bin/dropbearkey" \
        && -x "$guest_tools_cache/usr/bin/dbclient" \
        && -x "$guest_tools_cache/usr/bin/node" \
        && -x "$guest_tools_cache/usr/local/bin/npm" \
        && -x "$guest_tools_cache/usr/local/bin/npx" \
        && -f "$guest_tools_cache/usr/share/cmux-tui/fix-proctitle.js" \
        && ( "$STAGE_HARNESSES" -eq 1 || -x "$guest_tools_cache/usr/bin/rg" ) ]]
}

probe_binary_cached() {
    local probe_bin="$cmux_asset_dir/pty-attach-probe"
    local hash_file="$cmux_asset_dir/pty-attach-probe.src.sha256"
    [[ -x "$probe_bin" && -f "$hash_file" ]] || return 1
    local expected actual
    expected="$(cat "$hash_file" 2>/dev/null || true)"
    actual="$(sha256sum "$app_dir/tests/pty_attach_probe.c" | awk '{print $1}')"
    [[ -n "$expected" && "$expected" = "$actual" ]]
}

id_map_is_full_identity() {
    local map_file="$1"
    [[ -r "$map_file" ]] || return 1
    local line count=0 a b c extra
    while IFS= read -r line || [[ -n "$line" ]]; do
        [[ -n "${line//[[:space:]]/}" ]] || continue
        count=$((count + 1))
        [[ "$count" -eq 1 ]] || return 1
        read -r a b c extra <<< "$line" || return 1
        [[ -z "${extra:-}" && "$a" = "0" && "$b" = "0" && "$c" = "4294967295" ]] || return 1
    done < "$map_file"
    [[ "$count" -eq 1 ]]
}

linux_has_effective_cap_chown() {
    [[ -r /proc/self/status ]] || return 1
    local key val cap_hex=""
    while IFS=: read -r key val; do
        if [[ "$key" = "CapEff" ]]; then
            cap_hex="${val//[[:space:]]/}"
            break
        fi
    done < /proc/self/status
    [[ -n "$cap_hex" && "$cap_hex" =~ ^[0-9a-fA-F]+$ ]] || return 1
    local last_nibble="${cap_hex: -1}"
    (( (16#$last_nibble & 1) != 0 ))
}

host_requires_fakeroot() {
    if [[ "$host_os" != "Linux" ]]; then
        return 1
    fi
    if [[ -n "${FAKEROOTKEY:-}" ]]; then
        return 1
    fi
    if [[ "$EUID" -eq 0 ]] \
        && id_map_is_full_identity /proc/self/uid_map \
        && id_map_is_full_identity /proc/self/gid_map \
        && linux_has_effective_cap_chown; then
        return 1
    fi
    return 0
}

ensure_host_tools() {
    local missing=()
    local cmd
    for cmd in curl tar sha256sum awk install ln cp; do
        command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
    done

    if ! probe_binary_cached && ! find_static_c_compiler >/dev/null; then
        command -v clang >/dev/null 2>&1 || missing+=(clang)
        resolve_lld_linker >/dev/null || missing+=(lld)
        command -v debugfs >/dev/null 2>&1 || missing+=(debugfs)
        if [[ -z "$rootfs_img" || ! -f "$rootfs_img" ]]; then
            echo "error: ${arch}-linux-musl-gcc not found and STARRY_ROOTFS is unavailable for clang sysroot build" >&2
            exit 1
        fi
        if host_requires_fakeroot && ! command -v fakeroot >/dev/null 2>&1; then
            missing+=(fakeroot)
        fi
    fi

    if [[ -n "$rootfs_img" ]] && ! guest_tools_cached; then
        if [[ "$host_os" != "Linux" ]]; then
            echo "error: apps/starry/cmux-tui requires a Linux host to stage Alpine guest tools (got ${host_os}/${host_arch})" >&2
            exit 1
        fi
        for cmd in debugfs readelf; do
            command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
        done
        if host_requires_fakeroot && ! command -v fakeroot >/dev/null 2>&1; then
            missing+=(fakeroot)
        fi
        if [[ "$normalized_host_arch" != "$arch" ]]; then
            if qemu_runner="$(find_qemu_runner)"; then
                :
            else
                missing+=("qemu-${arch}-static")
            fi
        fi
    fi

    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi
    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi
    echo "error: missing required host tools: ${missing[*]}" >&2
    exit 1
}

host_https_fetch() {
    local url="$1"
    local dest="$2"
    if [[ "$url" != https://* ]]; then
        echo "error: refusing non-HTTPS download URL: $url" >&2
        return 1
    fi
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 20 "$url" -o "$dest"
}

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual
    [[ -f "$path" ]] || return 1
    actual="$(sha256sum "$path" | awk '{print $1}')"
    [[ "$actual" = "$expected" ]]
}

require_sha256() {
    local expected="$1"
    local path="$2"
    if ! verify_sha256 "$expected" "$path"; then
        echo "error: SHA-256 mismatch for $path (expected $expected)" >&2
        exit 1
    fi
}

prepare_cmux_tui_assets() {
    local bin="$cmux_asset_dir/cmux-tui"
    local hook="$cmux_asset_dir/cmux-tui-hook"
    mkdir -p "$cmux_asset_dir"

    if verify_sha256 "$CMUX_TUI_BIN_SHA256" "$bin" && verify_sha256 "$CMUX_TUI_HOOK_SHA256" "$hook"; then
        echo "prebuild: reusing cached ${CMUX_TUI_PKG} ${CMUX_TUI_VERSION} (SHA-256 verified)"
    else
        echo "prebuild: downloading ${CMUX_TUI_PKG} ${CMUX_TUI_VERSION}..."
        local tgz="$tmp_dir/cmux-tui.tgz"
        host_https_fetch "$CMUX_TUI_URL" "$tgz"
        mkdir -p "$tmp_dir/cmux-pkg"
        tar -xzf "$tgz" -C "$tmp_dir/cmux-pkg"
        require_sha256 "$CMUX_TUI_BIN_SHA256" "$tmp_dir/cmux-pkg/package/bin/cmux-tui"
        require_sha256 "$CMUX_TUI_HOOK_SHA256" "$tmp_dir/cmux-pkg/package/bin/cmux-tui-hook"
        install -m 0755 "$tmp_dir/cmux-pkg/package/bin/cmux-tui" "$bin.tmp.$$"
        install -m 0755 "$tmp_dir/cmux-pkg/package/bin/cmux-tui-hook" "$hook.tmp.$$"
        mv -f "$bin.tmp.$$" "$bin"
        mv -f "$hook.tmp.$$" "$hook"
    fi

    install -Dm0755 "$bin" "$overlay_dir/usr/local/bin/cmux-tui"
    install -Dm0755 "$hook" "$overlay_dir/usr/local/bin/cmux-tui-hook"
    ln -sf cmux-tui "$overlay_dir/usr/local/bin/cmux"
}

prepare_claude_assets() {
    local cached="$claude_asset_dir/claude"
    mkdir -p "$claude_asset_dir"

    if verify_sha256 "$CLAUDE_SHA256" "$cached"; then
        echo "prebuild: reusing cached claude ${CLAUDE_VERSION} (SHA-256 verified)"
    else
        echo "prebuild: downloading claude ${CLAUDE_VERSION} (linux-x64-musl)..."
        local dl="$tmp_dir/claude.download"
        host_https_fetch "$CLAUDE_URL" "$dl"
        require_sha256 "$CLAUDE_SHA256" "$dl"
        install -m 0755 "$dl" "$cached.tmp.$$"
        mv -f "$cached.tmp.$$" "$cached"
    fi

    install -Dm0755 "$cached" "$overlay_dir/usr/local/bin/claude"
}

prepare_codex_assets() {
    local codex_bin="$codex_asset_dir/codex"
    local rg_bin="$codex_asset_dir/rg"
    mkdir -p "$codex_asset_dir"

    if verify_sha256 "$CODEX_SHA256" "$codex_bin" && verify_sha256 "$RG_SHA256" "$rg_bin"; then
        echo "prebuild: reusing cached codex ${CODEX_VERSION} + rg (SHA-256 verified)"
    else
        echo "prebuild: downloading @openai/codex ${CODEX_VERSION}..."
        local tgz="$tmp_dir/codex.tgz"
        host_https_fetch "$CODEX_URL" "$tgz"
        mkdir -p "$tmp_dir/codex-pkg"
        tar -xzf "$tgz" -C "$tmp_dir/codex-pkg"
        local src_codex="$tmp_dir/codex-pkg/package/vendor/x86_64-unknown-linux-musl/codex/codex"
        local src_rg="$tmp_dir/codex-pkg/package/vendor/x86_64-unknown-linux-musl/path/rg"
        require_sha256 "$CODEX_SHA256" "$src_codex"
        require_sha256 "$RG_SHA256" "$src_rg"
        install -m 0755 "$src_codex" "$codex_bin.tmp.$$"
        install -m 0755 "$src_rg" "$rg_bin.tmp.$$"
        mv -f "$codex_bin.tmp.$$" "$codex_bin"
        mv -f "$rg_bin.tmp.$$" "$rg_bin"
    fi

    install -Dm0755 "$codex_bin" "$overlay_dir/usr/local/bin/codex"
    install -Dm0755 "$rg_bin" "$overlay_dir/usr/local/bin/rg"
}

run_in_staging() {
    if [[ "$host_os" = "Linux" && "$normalized_host_arch" = "$arch" ]]; then
        env -u LD_PRELOAD \
            SSL_CERT_FILE="$staging_root/etc/ssl/certs/ca-certificates.crt" \
            "$staging_root/lib/ld-musl-${arch}.so.1" \
            --library-path "$staging_root/lib:$staging_root/usr/lib:$staging_root/usr/local/lib" \
            "$@"
    else
        env -u LD_PRELOAD \
            QEMU_LD_PREFIX="$staging_root" \
            LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib:$staging_root/usr/local/lib" \
            "$qemu_runner" -U LD_PRELOAD -L "$staging_root" "$@"
    fi
}

alpine_https_mirrors() {
    local candidate existing seen
    local -a candidates=()
    local -a default_mirrors=(
        "https://dl-cdn.alpinelinux.org/alpine"
        "https://mirrors.tuna.tsinghua.edu.cn/alpine"
    )
    if [[ "${STARRY_APK_REGION:-}" = "china" ]]; then
        default_mirrors=(
            "https://mirrors.tuna.tsinghua.edu.cn/alpine"
            "https://dl-cdn.alpinelinux.org/alpine"
        )
    fi
    for candidate in \
        "${STARRY_APK_MIRROR:-}" \
        "${ALPINE_MIRROR:-}" \
        "${default_mirrors[@]}"; do
        [[ -n "$candidate" ]] || continue
        candidate="${candidate%/}"
        if [[ "$candidate" != https://* ]]; then
            echo "prebuild: ignoring non-HTTPS Alpine mirror '$candidate'" >&2
            continue
        fi
        seen=0
        for existing in "${candidates[@]}"; do
            if [[ "$existing" = "$candidate" ]]; then
                seen=1
                break
            fi
        done
        [[ "$seen" -eq 0 ]] && candidates+=("$candidate")
    done
    printf '%s\n' "${candidates[@]}"
}

fetch_alpine_index_https() {
    local alpine_branch="$1"
    local repo="$2"
    local local_repo_root="$3"
    local force_refresh="$4"
    local dest="$local_repo_root/$repo/$arch/APKINDEX.tar.gz"
    local extracted="$tmp_dir/APKINDEX.$repo"

    mkdir -p "$local_repo_root/$repo/$arch"
    if [[ "$force_refresh" -eq 1 || ! -s "$dest" ]]; then
        local mirror ok=0 tmp_dest="$dest.tmp.$$"
        while IFS= read -r mirror; do
            rm -f "$tmp_dest"
            if host_https_fetch "$mirror/$alpine_branch/$repo/$arch/APKINDEX.tar.gz" "$tmp_dest" 2>/dev/null \
                && tar -tzf "$tmp_dest" APKINDEX >/dev/null 2>&1; then
                mv -f "$tmp_dest" "$dest"
                ok=1
                break
            fi
        done < <(alpine_https_mirrors)
        rm -f "$tmp_dest"
        if [[ "$ok" -ne 1 ]]; then
            echo "error: failed to fetch HTTPS Alpine APKINDEX for ${alpine_branch}/${repo}/${arch}" >&2
            return 1
        fi
    fi

    tar -xzf "$dest" -O APKINDEX > "$extracted" 2>/dev/null
    [[ -s "$extracted" ]]
}

find_apk_repo_for_pkg_ver() {
    local pkg="$1"
    local ver="$2"
    local repo
    for repo in main community; do
        if awk -v pkg="$pkg" -v ver="$ver" '
            BEGIN { RS=""; FS="\n"; found = 0 }
            {
                p = ""; v = ""
                for (i = 1; i <= NF; i++) {
                    if ($i == "P:" pkg) p = pkg
                    else if ($i == "V:" ver) v = ver
                }
                if (p != "" && v != "") { found = 1; exit 0 }
            }
            END { exit(found ? 0 : 1) }
        ' "$tmp_dir/APKINDEX.$repo"; then
            printf '%s\n' "$repo"
            return 0
        fi
    done
    return 1
}

fetch_alpine_pkg_https() {
    local alpine_branch="$1"
    local repo="$2"
    local pkg="$3"
    local ver="$4"
    local local_repo_root="$5"
    local dest="$local_repo_root/$repo/$arch/${pkg}-${ver}.apk"

    if [[ -s "$dest" ]]; then
        return 0
    fi
    mkdir -p "$local_repo_root/$repo/$arch"
    local mirror tmp_dest="$dest.tmp.$$"
    while IFS= read -r mirror; do
        rm -f "$tmp_dest"
        if host_https_fetch "$mirror/$alpine_branch/$repo/$arch/${pkg}-${ver}.apk" "$tmp_dest" 2>/dev/null \
            && [[ -s "$tmp_dest" ]]; then
            mv -f "$tmp_dest" "$dest"
            return 0
        fi
    done < <(alpine_https_mirrors)
    rm -f "$tmp_dest"
    return 1
}

# Fetch APKINDEX.tar.gz and the exact resolved .apk closure on the host over
# HTTPS, then run staged `/sbin/apk add --no-network` against the local file
# repository. This avoids qemu-user guest TLS emulation failures while preserving
# both host TLS transport security and Alpine RSA package signature verification.
install_alpine_packages_via_host_https() {
    local alpine_branch="$1"
    local local_repo_root="$2"
    shift 2
    local -a pkgs=("$@")
    local repos_file="$tmp_dir/local-apk-repositories"
    printf '%s/main\n%s/community\n' "$local_repo_root" "$local_repo_root" > "$repos_file"

    local refresh
    for refresh in 0 1; do
        if ! fetch_alpine_index_https "$alpine_branch" main "$local_repo_root" "$refresh" \
            || ! fetch_alpine_index_https "$alpine_branch" community "$local_repo_root" "$refresh"; then
            [[ "$refresh" -eq 0 ]] && continue
            return 1
        fi

        local sim_out=""
        if ! sim_out="$(run_in_staging "$staging_root/sbin/apk" \
            add --simulate --no-network \
            --root "$staging_root" \
            --repositories-file "$repos_file" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --no-scripts \
            "${pkgs[@]}")"; then
            [[ "$refresh" -eq 0 ]] && continue
            return 1
        fi

        local -a resolved_pairs=()
        mapfile -t resolved_pairs < <(printf '%s\n' "$sim_out" | awk '
            {
                for (i = 1; i <= NF; i++) {
                    if ($i ~ /^(Installing|Upgrading|Downgrading|Reinstalling)$/) {
                        pkg = $(i + 1)
                        ver = $NF
                        gsub(/^[()]+|[()]+$/, "", ver)
                        if (pkg != "" && ver != "") {
                            print pkg " " ver
                        }
                        break
                    }
                }
            }
        ')
        if [[ ${#resolved_pairs[@]} -eq 0 ]]; then
            echo "error: apk --simulate produced an empty package plan" >&2
            return 1
        fi

        local pair pkg ver repo fetch_failed=0
        for pair in "${resolved_pairs[@]}"; do
            pkg="${pair%% *}"
            ver="${pair##* }"
            if ! repo="$(find_apk_repo_for_pkg_ver "$pkg" "$ver")"; then
                fetch_failed=1
                break
            fi
            if ! fetch_alpine_pkg_https "$alpine_branch" "$repo" "$pkg" "$ver" "$local_repo_root"; then
                fetch_failed=1
                break
            fi
        done
        if [[ "$fetch_failed" -ne 0 ]]; then
            if [[ "$refresh" -eq 0 ]]; then
                echo "prebuild: refreshing cached Alpine APKINDEX for ${alpine_branch}/${arch}..."
                continue
            fi
            echo "error: failed to download resolved Alpine packages via host HTTPS" >&2
            return 1
        fi

        if run_in_staging "$staging_root/sbin/apk" \
            add --no-network \
            --root "$staging_root" \
            --repositories-file "$repos_file" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --no-scripts \
            "${pkgs[@]}"; then
            return 0
        fi
        [[ "$refresh" -eq 0 ]] || return 1
    done
    return 1
}

normalize_guest_path() {
    local path="$1"
    local part
    local -a raw=()
    local -a parts=()
    local IFS="/"
    read -ra raw <<< "$path"
    for part in "${raw[@]}"; do
        case "$part" in
            ""|".") continue ;;
            "..")
                if [[ ${#parts[@]} -gt 0 ]]; then
                    unset 'parts[${#parts[@]}-1]'
                fi
                ;;
            *) parts+=("$part") ;;
        esac
    done
    local joined=""
    for part in "${parts[@]}"; do
        joined+="/$part"
    done
    printf '%s\n' "${joined:-/}"
}

resolve_in_staging() {
    local gp
    gp="$(normalize_guest_path "$1")"
    local hops=0
    local target dir
    while [[ -L "$staging_root$gp" ]]; do
        hops=$((hops + 1))
        if [[ "$hops" -gt 40 ]]; then
            echo "error: too many symlink levels resolving $1 in staging" >&2
            exit 1
        fi
        target="$(readlink "$staging_root$gp")"
        if [[ "$target" == /* ]]; then
            gp="$(normalize_guest_path "$target")"
        else
            dir="${gp%/*}"
            [[ -n "$dir" ]] || dir="/"
            gp="$(normalize_guest_path "$dir/$target")"
        fi
    done
    printf '%s\n' "$gp"
}

snapshot_base_libs() {
    local d entry gp resolved
    local -a gps=()
    local -a targets=()
    for d in lib usr/lib usr/local/lib; do
        [[ -d "$staging_root/$d" ]] || continue
        for entry in "$staging_root/$d"/*.so*; do
            [[ -e "$entry" || -L "$entry" ]] || continue
            gp="/$d/${entry##*/}"
            resolved="$(resolve_in_staging "$gp")"
            [[ -f "$staging_root$resolved" ]] || continue
            gps+=("$gp")
            targets+=("$staging_root$resolved")
        done
    done
    if [[ ${#targets[@]} -eq 0 ]]; then
        return 0
    fi
    local -a hashes=()
    mapfile -t hashes < <(sha256sum "${targets[@]}" | awk '{print $1}')
    local i
    for ((i = 0; i < ${#gps[@]}; i++)); do
        base_lib_sha256["${gps[$i]}"]="${hashes[$i]}"
    done
}

lib_unchanged_from_base() {
    local gp="$1"
    local resolved_gp="$2"
    local prev="${base_lib_sha256[$gp]:-}"
    [[ -n "$prev" ]] || return 1
    local curr
    curr="$(sha256sum "$staging_root$resolved_gp" | awk '{print $1}')"
    [[ "$curr" = "$prev" ]]
}

copy_to_tools_cache() {
    local dest_root="$1"
    local guest_path="$2"
    local mode="$3"
    local resolved_gp src dst
    resolved_gp="$(resolve_in_staging "$guest_path")"
    src="$staging_root$resolved_gp"
    dst="$dest_root$guest_path"
    [[ -f "$src" ]] || { echo "error: missing $guest_path in staging rootfs" >&2; exit 1; }
    install -Dm"$mode" "$src" "$dst"
}

copy_so_closure_to_cache() {
    local dest_root="$1"
    shift
    local pending=("$@")
    local seen=" "
    local gp resolved_gp lib d gp_lib resolved_lib
    while [[ ${#pending[@]} -gt 0 ]]; do
        gp="${pending[0]}"
        pending=("${pending[@]:1}")
        case "$seen" in
            *" $gp "*) continue ;;
        esac
        seen+="$gp "
        resolved_gp="$(resolve_in_staging "$gp")"
        while IFS= read -r lib; do
            case "$lib" in
                ""|ld-musl-*.so*|libc.musl-*.so*|libc.so*) continue ;;
            esac
            for d in lib usr/lib usr/local/lib; do
                gp_lib="/$d/$lib"
                if [[ -e "$staging_root$gp_lib" || -L "$staging_root$gp_lib" ]]; then
                    resolved_lib="$(resolve_in_staging "$gp_lib")"
                    [[ -f "$staging_root$resolved_lib" ]] || continue
                    if ! lib_unchanged_from_base "$gp_lib" "$resolved_lib"; then
                        copy_to_tools_cache "$dest_root" "$gp_lib" 0644
                    fi
                    pending+=("$gp_lib")
                    break
                fi
            done
        done < <(readelf -d "$staging_root$resolved_gp" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')
    done
}

detect_alpine_branch() {
    if [[ -f "$staging_root/etc/alpine-release" ]]; then
        local rel_ver
        rel_ver="$(cut -d. -f1,2 "$staging_root/etc/alpine-release" | tr -d '[:space:]')"
        if [[ -n "$rel_ver" ]]; then
            printf 'v%s\n' "$rel_ver"
            return 0
        fi
    fi
    printf 'v3.23\n'
}

prepare_alpine_guest_tools() {
    if guest_tools_cached; then
        echo "prebuild: reusing cached Alpine guest tools (${arch})"
        find "$guest_tools_cache" -mindepth 1 -maxdepth 1 ! -name '.closure-v5' -exec cp -a {} "$overlay_dir/" \;
        return 0
    fi

    if [[ -z "$rootfs_img" || ! -f "$rootfs_img" ]]; then
        echo "prebuild: STARRY_ROOTFS not provided; skipping optional Alpine guest tools staging"
        return 0
    fi

    if [[ -z "$staging_root" ]]; then
        staging_root="$(mktemp -d "${TMPDIR:-/tmp}/starry-cmux-staging.XXXXXX")"
        own_staging=1
    fi

    chmod -R u+rwX "$staging_root" 2>/dev/null || true
    rm -rf "$staging_root"
    mkdir -p "$staging_root"

    local -a extract_cmd=(debugfs)
    if host_requires_fakeroot; then
        extract_cmd=(fakeroot -- debugfs)
    fi
    "${extract_cmd[@]}" -R "rdump / $staging_root" "$rootfs_img" >/dev/null
    [[ -x "$staging_root/sbin/apk" ]] || { echo "error: base rootfs missing /sbin/apk" >&2; exit 1; }

    local alpine_branch local_repo_root
    alpine_branch="$(detect_alpine_branch)"
    local_repo_root="${apk_repo_root}/${alpine_branch}"
    mkdir -p "$local_repo_root"

    snapshot_base_libs

    local -a pkgs=(bash curl dropbear dropbear-dbclient dropbear-ssh nodejs icu-data-full npm)
    local -a closure_roots=(
        /bin/bash /usr/bin/curl /usr/sbin/dropbear /usr/bin/dropbearkey /usr/bin/dbclient /usr/bin/node
    )
    if [[ "$STAGE_HARNESSES" -eq 0 ]]; then
        pkgs+=(ripgrep)
        closure_roots+=(/usr/bin/rg)
    fi

    echo "prebuild: staging Alpine ${alpine_branch} (${arch}) guest tools via host HTTPS + signed offline apk..."
    install_alpine_packages_via_host_https "$alpine_branch" "$local_repo_root" "${pkgs[@]}"

    local stage_cache="$tmp_dir/guest-tools-stage"
    mkdir -p "$stage_cache/usr/bin" "$stage_cache/usr/local/bin" "$stage_cache/usr/share/cmux-tui" "$stage_cache/etc/profile.d"
    copy_to_tools_cache "$stage_cache" /bin/bash 0755
    copy_to_tools_cache "$stage_cache" /usr/bin/curl 0755
    copy_to_tools_cache "$stage_cache" /usr/sbin/dropbear 0755
    copy_to_tools_cache "$stage_cache" /usr/bin/dropbearkey 0755
    copy_to_tools_cache "$stage_cache" /usr/bin/dbclient 0755
    copy_to_tools_cache "$stage_cache" /usr/bin/node 0755
    if [[ "$STAGE_HARNESSES" -eq 0 ]]; then
        copy_to_tools_cache "$stage_cache" /usr/bin/rg 0755
    fi
    ln -sf node "$stage_cache/usr/bin/nodejs"
    ln -sf dbclient "$stage_cache/usr/bin/ssh"
    copy_so_closure_to_cache "$stage_cache" "${closure_roots[@]}"

    # If apk upgraded musl itself for Node.js, stage the updated loader too.
    local loader_gp="/lib/ld-musl-${arch}.so.1"
    if [[ -e "$staging_root$loader_gp" ]]; then
        local resolved_loader
        resolved_loader="$(resolve_in_staging "$loader_gp")"
        if [[ -f "$staging_root$resolved_loader" ]] && ! lib_unchanged_from_base "$loader_gp" "$resolved_loader"; then
            copy_to_tools_cache "$stage_cache" "$loader_gp" 0755
        fi
    fi

    if [[ -d "$staging_root/usr/share/icu" ]]; then
        mkdir -p "$stage_cache/usr/share/icu"
        cp -a "$staging_root/usr/share/icu/." "$stage_cache/usr/share/icu/"
    fi

    # Bundle npm's ~2,000 small JS files into a single archive so debugfs overlay
    # verification checks 1 file instead of spawning 2,000 debugfs subprocesses.
    [[ -d "$staging_root/usr/lib/node_modules/npm" ]] || {
        echo "error: missing /usr/lib/node_modules/npm in staging rootfs" >&2
        exit 1
    }
    tar -czf "$stage_cache/usr/share/cmux-tui/npm.tar.gz" \
        -C "$staging_root/usr/lib/node_modules" npm

    # Keep process.title assignments inside JavaScript so Node CLI tools do not
    # overwrite adjacent argv/env stack memory via libuv uv_set_process_title().
    cat > "$stage_cache/usr/share/cmux-tui/fix-proctitle.js" <<'FIXEOF'
'use strict';
let currentTitle = process.argv0 || 'node';
Object.defineProperty(process, 'title', {
  get() {
    return currentTitle;
  },
  set(value) {
    currentTitle = String(value);
  },
  configurable: true,
  enumerable: true,
});
FIXEOF
    chmod 0644 "$stage_cache/usr/share/cmux-tui/fix-proctitle.js"

    cat > "$stage_cache/etc/profile.d/cmux-node.sh" <<'PROFEOF'
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1
export DISABLE_ERROR_REPORTING=1
if [ -n "${CMUX_TUI_AGENT_SHIMS:-}" ]; then
    case ":${PATH:-}:" in
        *":${CMUX_TUI_AGENT_SHIMS}:"*) ;;
        *) export PATH="${CMUX_TUI_AGENT_SHIMS}:${PATH:-/usr/local/bin:/usr/bin:/bin:/sbin}" ;;
    esac
fi
case " ${NODE_OPTIONS:-} " in
    *"/usr/share/cmux-tui/fix-proctitle.js"*) ;;
    *)
        export NODE_OPTIONS="${NODE_OPTIONS:+${NODE_OPTIONS} }--require /usr/share/cmux-tui/fix-proctitle.js"
        ;;
esac
PROFEOF
    chmod 0644 "$stage_cache/etc/profile.d/cmux-node.sh"

    cat > "$stage_cache/usr/local/bin/npm" <<'NPMEOF'
#!/bin/sh
set -eu
if [ ! -f /usr/lib/node_modules/npm/bin/npm-cli.js ]; then
    mkdir -p /usr/lib/node_modules
    tmp_npm="$(mktemp -d /usr/lib/node_modules/.npm-extract.XXXXXX)"
    if tar -xzf /usr/share/cmux-tui/npm.tar.gz -C "$tmp_npm" && [ -d "$tmp_npm/npm" ]; then
        rm -rf /usr/lib/node_modules/npm
        mv "$tmp_npm/npm" /usr/lib/node_modules/npm
        rmdir "$tmp_npm" 2>/dev/null || rm -rf "$tmp_npm"
    else
        rm -rf "$tmp_npm"
        exit 1
    fi
fi
case " ${NODE_OPTIONS:-} " in
    *"/usr/share/cmux-tui/fix-proctitle.js"*) ;;
    *)
        export NODE_OPTIONS="${NODE_OPTIONS:+${NODE_OPTIONS} }--require /usr/share/cmux-tui/fix-proctitle.js"
        ;;
esac
exec /usr/bin/node /usr/lib/node_modules/npm/bin/npm-cli.js "$@"
NPMEOF
    chmod 0755 "$stage_cache/usr/local/bin/npm"

    cat > "$stage_cache/usr/local/bin/npx" <<'NPXEOF'
#!/bin/sh
set -eu
if [ ! -f /usr/lib/node_modules/npm/bin/npx-cli.js ]; then
    mkdir -p /usr/lib/node_modules
    tmp_npm="$(mktemp -d /usr/lib/node_modules/.npm-extract.XXXXXX)"
    if tar -xzf /usr/share/cmux-tui/npm.tar.gz -C "$tmp_npm" && [ -d "$tmp_npm/npm" ]; then
        rm -rf /usr/lib/node_modules/npm
        mv "$tmp_npm/npm" /usr/lib/node_modules/npm
        rmdir "$tmp_npm" 2>/dev/null || rm -rf "$tmp_npm"
    else
        rm -rf "$tmp_npm"
        exit 1
    fi
fi
case " ${NODE_OPTIONS:-} " in
    *"/usr/share/cmux-tui/fix-proctitle.js"*) ;;
    *)
        export NODE_OPTIONS="${NODE_OPTIONS:+${NODE_OPTIONS} }--require /usr/share/cmux-tui/fix-proctitle.js"
        ;;
esac
exec /usr/bin/node /usr/lib/node_modules/npm/bin/npx-cli.js "$@"
NPXEOF
    chmod 0755 "$stage_cache/usr/local/bin/npx"

    : > "$stage_cache/.closure-v5"

    rm -rf "$guest_tools_cache"
    mkdir -p "$(dirname "$guest_tools_cache")"
    mv "$stage_cache" "$guest_tools_cache"
    find "$guest_tools_cache" -mindepth 1 -maxdepth 1 ! -name '.closure-v5' -exec cp -a {} "$overlay_dir/" \;
}

compile_pty_attach_probe() {
    local probe_bin="$cmux_asset_dir/pty-attach-probe"
    local hash_file="$cmux_asset_dir/pty-attach-probe.src.sha256"
    if probe_binary_cached; then
        return 0
    fi

    local cc="" tmp_probe="$probe_bin.tmp.$$"
    rm -f "$tmp_probe"
    if cc="$(find_static_c_compiler)"; then
        "$cc" -static -O2 -Wall -Wextra -Werror \
            "$app_dir/tests/pty_attach_probe.c" \
            -o "$tmp_probe"
    else
        local linker sysroot gcc_dir
        linker="$(resolve_lld_linker)"
        if [[ -n "$staging_root" && -d "$staging_root/usr/include" && -f "$staging_root/usr/lib/libc.a" ]]; then
            sysroot="$staging_root"
        else
            sysroot="$tmp_dir/probe-sysroot"
            mkdir -p "$sysroot/usr"
            local -a extract_cmd=(debugfs)
            if host_requires_fakeroot; then
                extract_cmd=(fakeroot -- debugfs)
            fi
            "${extract_cmd[@]}" -R "rdump /usr/include $sysroot/usr" "$rootfs_img" >/dev/null
            "${extract_cmd[@]}" -R "rdump /usr/lib $sysroot/usr" "$rootfs_img" >/dev/null
            if [[ ! -f "$sysroot/usr/include/unistd.h" || ! -f "$sysroot/usr/lib/libc.a" ]]; then
                echo "error: debugfs extraction of Alpine C headers/static libc into $sysroot failed" >&2
                exit 1
            fi
        fi
        gcc_dir="$(find "$sysroot/usr/lib/gcc" -name 'crtbeginT.o' -exec dirname {} \; 2>/dev/null | head -n 1)"
        if [[ -z "$gcc_dir" ]]; then
            echo "error: could not locate GCC crtbeginT.o in Alpine sysroot ($sysroot)" >&2
            exit 1
        fi
        clang \
            --target="${arch}-linux-musl" \
            --sysroot="$sysroot" \
            --gcc-toolchain="$sysroot/usr" \
            -B"$gcc_dir" \
            -L"$gcc_dir" \
            --ld-path="$linker" \
            -static -O2 -Wall -Wextra -Werror \
            "$app_dir/tests/pty_attach_probe.c" \
            -o "$tmp_probe"
    fi

    mv -f "$tmp_probe" "$probe_bin"
    sha256sum "$app_dir/tests/pty_attach_probe.c" | awk '{print $1}' > "$hash_file.tmp.$$"
    mv -f "$hash_file.tmp.$$" "$hash_file"
}

build_guest_tests() {
    compile_pty_attach_probe
    install -Dm0755 "$cmux_asset_dir/pty-attach-probe" "$overlay_dir/usr/libexec/cmux-tui/pty-attach-probe"
    install -Dm0755 "$app_dir/tests/cmux-tui-smoke.sh" "$overlay_dir/usr/bin/cmux-tui-smoke.sh"
    mkdir -p "$overlay_dir/etc/profile.d" "$overlay_dir/root"
    chmod 0700 "$overlay_dir/root"
    cat > "$overlay_dir/etc/profile.d/cmux-node.sh" <<'PROFEOF'
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1
export DISABLE_ERROR_REPORTING=1
if [ -n "${CMUX_TUI_AGENT_SHIMS:-}" ]; then
    case ":${PATH:-}:" in
        *":${CMUX_TUI_AGENT_SHIMS}:"*) ;;
        *) export PATH="${CMUX_TUI_AGENT_SHIMS}:${PATH:-/usr/local/bin:/usr/bin:/bin:/sbin}" ;;
    esac
fi
case " ${NODE_OPTIONS:-} " in
    *"/usr/share/cmux-tui/fix-proctitle.js"*) ;;
    *)
        export NODE_OPTIONS="${NODE_OPTIONS:+${NODE_OPTIONS} }--require /usr/share/cmux-tui/fix-proctitle.js"
        ;;
esac
PROFEOF
    chmod 0644 "$overlay_dir/etc/profile.d/cmux-node.sh"
}

ensure_host_tools
prepare_cmux_tui_assets
if [[ "$STAGE_HARNESSES" -eq 1 ]]; then
    prepare_claude_assets
    prepare_codex_assets
fi
prepare_alpine_guest_tools
build_guest_tests
echo "prebuild: cmux-tui (${arch}) overlay ready in $overlay_dir"
