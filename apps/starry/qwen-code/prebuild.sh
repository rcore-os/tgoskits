#!/usr/bin/env bash
# Provision Node.js (>=22), Alpine guest CLI tools (bash, rg, curl),
# pinned @qwen-code/qwen-code@0.29.7, and the shared Mock-LLM test suite
# into the StarryOS x86_64 rootfs overlay.
set -euo pipefail

host_os="$(uname -s)"
host_arch="$(uname -m)"
if [[ "$host_os" != "Linux" ]]; then
    echo "error: apps/starry/qwen-code prebuild requires a Linux host to run staged Alpine apk (got ${host_os}/${host_arch})" >&2
    exit 1
fi

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:-x86_64}"
rootfs_img="${STARRY_ROOTFS:-}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
staging_parent="${STARRY_STAGING_ROOT:-}"
staging_root=""

QWEN_VERSION="0.29.7"
QWEN_SHA256="b88af82c858d6adc0f60da7e57a621e30f18a32fb59185812e77498e6dba2af1"
QWEN_URL="${QWEN_CODE_TARBALL_URL:-https://registry.npmjs.org/@qwen-code/qwen-code/-/qwen-code-${QWEN_VERSION}.tgz}"

asset_dir="${QWEN_ASSET_DIR:-$workspace/target/qwen-code/assets/${QWEN_VERSION}}"
apk_cache_root="${QWEN_APK_CACHE_ROOT:-$workspace/target/qwen-code/apk-cache}"
tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-qwen-code.XXXXXX")"

cleanup() {
    rm -rf "$tmp_dir"
    if [[ -n "$staging_root" && -d "$staging_root" ]]; then
        chmod -R u+rwX "$staging_root" 2>/dev/null || true
        rm -rf "$staging_root"
    fi
}
trap cleanup EXIT INT TERM

if [[ "$arch" != "x86_64" ]]; then
    echo "error: apps/starry/qwen-code currently supports x86_64 only (got $arch)" >&2
    exit 1
fi
[[ -n "$overlay_dir" ]] || { echo "error: STARRY_OVERLAY_DIR is required" >&2; exit 1; }
[[ -n "$rootfs_img" ]]  || { echo "error: STARRY_ROOTFS is required" >&2; exit 1; }

if [[ -n "$staging_parent" ]]; then
    mkdir -p "$staging_parent"
    staging_root="$(mktemp -d "$staging_parent/qwen-staging.XXXXXX")"
else
    staging_root="$(mktemp -d "${TMPDIR:-/tmp}/starry-qwen-staging.XXXXXX")"
fi

qemu_runner=""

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
    for cmd in curl sha256sum tar gzip install readelf debugfs dumpe2fs truncate e2fsck resize2fs awk sed grep du python3; do
        command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
    done

    if host_requires_fakeroot; then
        command -v fakeroot >/dev/null 2>&1 || missing+=(fakeroot)
    fi

    if [[ "$host_os" != "Linux" || "$host_arch" != "x86_64" ]]; then
        if qemu_runner="$(find_qemu_runner)"; then
            :
        else
            missing+=(qemu-x86_64-static)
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

verify_sha256() {
    local expected="$1"
    local path="$2"
    local actual
    actual="$(sha256sum "$path" | awk '{print $1}')"
    [[ "$actual" = "$expected" ]]
}

prepare_qwen_bundle() {
    local cached="$asset_dir/qwen-code-${QWEN_VERSION}.tgz"
    mkdir -p "$asset_dir"
    if [[ -f "$cached" ]] && verify_sha256 "$QWEN_SHA256" "$cached"; then
        echo "prebuild: reusing cached @qwen-code/qwen-code@${QWEN_VERSION} (SHA-256 verified)"
    else
        if [[ -f "$cached" ]]; then
            echo "prebuild: cached tarball failed SHA-256 verification; re-downloading..." >&2
        fi
        echo "prebuild: downloading @qwen-code/qwen-code@${QWEN_VERSION}..."
        local tmp_tgz="$tmp_dir/qwen-code.download.tgz"
        curl -fsSL "$QWEN_URL" -o "$tmp_tgz"
        if ! verify_sha256 "$QWEN_SHA256" "$tmp_tgz"; then
            echo "error: SHA-256 mismatch for downloaded $QWEN_URL" >&2
            exit 1
        fi
        mv -f "$tmp_tgz" "$cached"
        printf '%s  %s\n' "$QWEN_SHA256" "$(basename "$cached")" > "$asset_dir/qwen-code-${QWEN_VERSION}.tgz.sha256"
    fi

    local unpack_dir="$tmp_dir/qwen-unpack"
    mkdir -p "$unpack_dir"
    tar -xzf "$cached" -C "$unpack_dir"
    local pkg_root="$unpack_dir/package"
    [[ -f "$pkg_root/package.json" ]] || { echo "error: qwen tarball missing package/package.json" >&2; exit 1; }

    local cli_entry
    cli_entry="$(python3 - "$pkg_root/package.json" "$QWEN_VERSION" << 'PY'
import json, sys
pkg_path, expected_ver = sys.argv[1], sys.argv[2]
with open(pkg_path, "r", encoding="utf-8") as f:
    pkg = json.load(f)
if pkg.get("name") != "@qwen-code/qwen-code":
    raise SystemExit(f"unexpected package name: {pkg.get('name')}")
if pkg.get("version") != expected_ver:
    raise SystemExit(f"unexpected package version: {pkg.get('version')} != {expected_ver}")
bin_map = pkg.get("bin") or {}
entry = bin_map.get("qwen") if isinstance(bin_map, dict) else None
if not entry:
    raise SystemExit("package.json missing bin.qwen entry")
print(entry)
PY
)"
    [[ -f "$pkg_root/$cli_entry" ]] || { echo "error: missing CLI entry $cli_entry in unpacked qwen package" >&2; exit 1; }

    rm -rf "$overlay_dir/opt/qwen-code"
    mkdir -p "$overlay_dir/opt/qwen-code" "$overlay_dir/usr/local/bin"
    cp -a "$pkg_root/." "$overlay_dir/opt/qwen-code/"

    cat > "$overlay_dir/usr/local/bin/qwen" <<EOF
#!/bin/sh
exec /usr/bin/node /opt/qwen-code/${cli_entry} "\$@"
EOF
    chmod 0755 "$overlay_dir/usr/local/bin/qwen"
}

run_in_staging() {
    local loader_gp cert_gp
    loader_gp="$(resolve_in_staging "/lib/ld-musl-x86_64.so.1")"
    cert_gp="$(resolve_in_staging "/etc/ssl/certs/ca-certificates.crt")"
    if [[ "$host_os" = "Linux" && "$host_arch" = "x86_64" ]]; then
        env -u LD_PRELOAD \
            SSL_CERT_FILE="$staging_root$cert_gp" \
            "$staging_root$loader_gp" \
            --library-path "$staging_root/lib:$staging_root/usr/lib:$staging_root/usr/local/lib" \
            "$@"
    else
        env -u LD_PRELOAD \
            QEMU_LD_PREFIX="$staging_root" \
            LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib:$staging_root/usr/local/lib" \
            "$qemu_runner" -U LD_PRELOAD -L "$staging_root" "$@"
    fi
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
    local remaining
    remaining="$(normalize_guest_path "$1")"
    local hops=0
    local resolved=""
    local part target rest
    local -a segs=()

    while :; do
        resolved=""
        local IFS="/"
        read -ra segs <<< "${remaining#/}"
        local restarted=0
        local idx
        for ((idx = 0; idx < ${#segs[@]}; idx++)); do
            part="${segs[$idx]}"
            [[ -n "$part" ]] || continue
            local candidate="${resolved}/${part}"
            if [[ -L "$staging_root$candidate" ]]; then
                hops=$((hops + 1))
                if [[ "$hops" -gt 40 ]]; then
                    echo "error: too many symlink levels resolving $1 in staging" >&2
                    exit 1
                fi
                target="$(readlink "$staging_root$candidate")"
                rest=""
                local j
                for ((j = idx + 1; j < ${#segs[@]}; j++)); do
                    [[ -n "${segs[$j]}" ]] && rest+="/${segs[$j]}"
                done
                if [[ "$target" == /* ]]; then
                    remaining="$(normalize_guest_path "${target}${rest}")"
                else
                    remaining="$(normalize_guest_path "${resolved:-/}/${target}${rest}")"
                fi
                restarted=1
                break
            fi
            resolved="$candidate"
        done
        if [[ "$restarted" -eq 0 ]]; then
            printf '%s\n' "${resolved:-/}"
            return 0
        fi
    done
}

copy_to_overlay() {
    local guest_path="$1"
    local mode="$2"
    local resolved_gp src dst
    resolved_gp="$(resolve_in_staging "$guest_path")"
    src="$staging_root$resolved_gp"
    dst="$overlay_dir$guest_path"
    [[ -f "$src" ]] || { echo "error: missing $guest_path in staging rootfs" >&2; exit 1; }
    install -Dm"$mode" "$src" "$dst"
}

copy_so_closure() {
    local pending=("$@")
    local seen=" "
    local gp resolved_gp lib d gp_lib resolved_lib found readelf_out
    while [[ ${#pending[@]} -gt 0 ]]; do
        gp="${pending[0]}"
        pending=("${pending[@]:1}")
        case "$seen" in
            *" $gp "*) continue ;;
        esac
        seen+="$gp "
        resolved_gp="$(resolve_in_staging "$gp")"
        if ! readelf_out="$(LC_ALL=C readelf -d "$staging_root$resolved_gp")"; then
            echo "error: readelf -d failed for $gp ($staging_root$resolved_gp)" >&2
            exit 1
        fi
        while IFS= read -r lib; do
            [[ -n "$lib" ]] || continue
            found=0
            for d in lib usr/lib usr/local/lib; do
                gp_lib="/$d/$lib"
                resolved_lib="$(resolve_in_staging "$gp_lib")"
                if [[ -f "$staging_root$resolved_lib" ]]; then
                    case "$lib" in
                        ld-musl-*.so*|libc.musl-*.so*)
                            copy_to_overlay "$gp_lib" 0755
                            ;;
                        *)
                            copy_to_overlay "$gp_lib" 0644
                            ;;
                    esac
                    pending+=("$gp_lib")
                    found=1
                    break
                fi
            done
            if [[ "$found" -ne 1 ]]; then
                echo "error: unresolved shared library '$lib' required by $gp" >&2
                exit 1
            fi
        done <<< "$(printf '%s\n' "$readelf_out" | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')"
    done
}

detect_base_alpine_branch() {
    if [[ -f "$staging_root/etc/alpine-release" ]]; then
        local rel_ver
        rel_ver="$(cut -d. -f1,2 "$staging_root/etc/alpine-release" | tr -d '[:space:]')"
        if [[ -n "$rel_ver" ]]; then
            printf 'v%s\n' "$rel_ver"
            return 0
        fi
    fi
    printf 'v3.22\n'
}

extract_rootfs_to_staging() {
    local -a extract_cmd
    if host_requires_fakeroot; then
        extract_cmd=(fakeroot -- debugfs)
    else
        extract_cmd=(debugfs)
    fi
    "${extract_cmd[@]}" -R "rdump / $staging_root" "$rootfs_img" >/dev/null
}

validate_staging_extraction() {
    local ls_out line entry
    local -a entries=() missing=() fields=()
    ls_out="$(debugfs -R "ls -p /" "$rootfs_img")"
    while IFS= read -r line; do
        [[ -n "${line//[[:space:]]/}" ]] || continue
        [[ "$line" == /* ]] || {
            echo "error: malformed debugfs ls -p entry: $line" >&2
            exit 1
        }
        IFS='/' read -ra fields <<< "${line#/}"
        entry="${fields[4]:-}"
        case "$entry" in
            ""|"."|"..") continue ;;
            *) entries+=("$entry") ;;
        esac
    done <<< "$ls_out"

    if [[ ${#entries[@]} -eq 0 ]]; then
        echo "error: rootfs extraction into $staging_root is invalid; debugfs listed no top-level entries" >&2
        exit 1
    fi

    for entry in "${entries[@]}"; do
        if [[ ! -e "$staging_root/$entry" && ! -L "$staging_root/$entry" ]]; then
            missing+=("$entry")
        fi
    done
    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "error: rootfs extraction into $staging_root is incomplete; missing top-level entries: ${missing[*]}" >&2
        exit 1
    fi

    local req
    for req in sbin/apk etc/apk lib usr/lib usr/bin lib/ld-musl-x86_64.so.1; do
        if [[ ! -e "$staging_root/$req" && ! -L "$staging_root/$req" ]]; then
            echo "error: extracted staging rootfs missing required path: $req" >&2
            exit 1
        fi
    done
    [[ -x "$staging_root/sbin/apk" ]] || { echo "error: base rootfs missing /sbin/apk" >&2; exit 1; }
}

verify_staged_node() {
    local expected_major="$1"
    local node_gp
    node_gp="$(resolve_in_staging "/usr/bin/node")"
    [[ -x "$staging_root$node_gp" ]] || { echo "error: /usr/bin/node missing after apk install" >&2; exit 1; }

    local nodever
    if [[ "$host_os" = "Linux" && "$host_arch" = "x86_64" ]]; then
        nodever="$(run_in_staging "$staging_root$node_gp" -p 'process.versions.node')"
    else
        nodever="$(run_in_staging "$staging_root$node_gp" --jitless -p 'process.versions.node')"
    fi

    local actual_major="${nodever%%.*}"
    if [[ -n "$expected_major" && "$actual_major" != "$expected_major" ]]; then
        echo "error: expected Node $expected_major.x but got v$nodever" >&2
        exit 1
    fi
    if [[ ! "$actual_major" =~ ^[0-9]+$ || "$actual_major" -lt 22 ]]; then
        echo "error: Qwen Code $QWEN_VERSION requires Node >=22, got v$nodever" >&2
        exit 1
    fi
    echo "prebuild: verified staged Node.js v$nodever"
}

prepare_guest_runtime() {
    extract_rootfs_to_staging
    validate_staging_extraction

    local base_branch alpine_branch node_major
    base_branch="$(detect_base_alpine_branch)"
    node_major="${QWEN_NODE_MAJOR:-}"
    case "$node_major" in
        "")
            alpine_branch="$base_branch"
            case "$alpine_branch" in
                v3.22) node_major="22" ;;
                v3.23) node_major="24" ;;
                *) node_major="" ;;
            esac
            ;;
        22) alpine_branch="v3.22" ;;
        24) alpine_branch="v3.23" ;;
        *)
            echo "error: QWEN_NODE_MAJOR must be empty, 22, or 24 (got '$node_major')" >&2
            exit 2
            ;;
    esac

    local apk_cache_dir="${apk_cache_root}/${arch}-${alpine_branch}"
    mkdir -p "$apk_cache_dir"

    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true
    # Reuse the base rootfs mirror host if present and branch matches; otherwise pin Alpine CDN for the selected branch.
    if [[ "$alpine_branch" != "$base_branch" || ! -s "$staging_root/etc/apk/repositories" ]]; then
        mkdir -p "$staging_root/etc/apk"
        printf "https://dl-cdn.alpinelinux.org/alpine/%s/main\nhttps://dl-cdn.alpinelinux.org/alpine/%s/community\n" \
            "$alpine_branch" "$alpine_branch" > "$staging_root/etc/apk/repositories"
    fi

    local apk_gp
    apk_gp="$(resolve_in_staging "/sbin/apk")"
    local -a apk_args=(
        add
        --root "$staging_root"
        --repositories-file "$staging_root/etc/apk/repositories"
        --keys-dir "$staging_root/etc/apk/keys"
        --cache-dir "$apk_cache_dir"
        --no-scripts
    )
    local -a pkgs=(nodejs icu-data-full bash ripgrep curl ca-certificates)
    local need_git=0
    if [[ ! -x "$staging_root$(resolve_in_staging "/usr/bin/git")" ]]; then
        pkgs+=(git)
        need_git=1
    fi

    echo "prebuild: installing Alpine ${alpine_branch} runtime closure (${pkgs[*]}) (cache: $apk_cache_dir)..."
    if compgen -G "$apk_cache_dir/*.apk" >/dev/null; then
        if run_in_staging "$staging_root$apk_gp" "${apk_args[@]}" --no-network "${pkgs[@]}"; then
            echo "prebuild: installed guest runtime from offline apk cache"
        else
            echo "prebuild: offline apk cache miss; fetching from Alpine repositories..." >&2
            run_in_staging "$staging_root$apk_gp" "${apk_args[@]}" "${pkgs[@]}"
        fi
    else
        run_in_staging "$staging_root$apk_gp" "${apk_args[@]}" "${pkgs[@]}"
    fi

    verify_staged_node "$node_major"

    local -a bins_to_copy=(/usr/bin/node /bin/bash /usr/bin/rg /usr/bin/curl)
    if [[ "$need_git" -eq 1 ]]; then
        bins_to_copy+=(/usr/bin/git)
    fi
    local bin_gp
    for bin_gp in "${bins_to_copy[@]}"; do
        copy_to_overlay "$bin_gp" 0755
    done
    copy_so_closure "${bins_to_copy[@]}"

    # Ensure PT_INTERP musl dynamic loader exists at its exact ELF interpreter path.
    local node_resolved interp_out interp
    node_resolved="$(resolve_in_staging "/usr/bin/node")"
    if ! interp_out="$(LC_ALL=C readelf -l "$staging_root$node_resolved")"; then
        echo "error: readelf -l failed for /usr/bin/node" >&2
        exit 1
    fi
    interp="$(printf '%s\n' "$interp_out" | sed -n 's/.*program interpreter: \(.*\)\]/\1/p' | tr -d ' ')"
    [[ -n "$interp" ]] || { echo "error: failed to read PT_INTERP from staged /usr/bin/node" >&2; exit 1; }
    copy_to_overlay "$interp" 0755

    # Copy full ICU data table and verify icudt*.dat is present.
    if [[ ! -d "$staging_root/usr/share/icu" ]] || ! find "$staging_root/usr/share/icu" -name 'icudt*.dat' -print -quit | grep -q .; then
        echo "error: icu-data-full archive (icudt*.dat) missing under $staging_root/usr/share/icu" >&2
        exit 1
    fi
    mkdir -p "$overlay_dir/usr/share/icu"
    cp -a "$staging_root/usr/share/icu/." "$overlay_dir/usr/share/icu/"

    if [[ -f "$staging_root/etc/ld-musl-${arch}.path" ]]; then
        install -Dm0644 "$staging_root/etc/ld-musl-${arch}.path" "$overlay_dir/etc/ld-musl-${arch}.path"
    else
        mkdir -p "$overlay_dir/etc"
        printf '/lib\n/usr/lib\n/usr/local/lib\n' > "$overlay_dir/etc/ld-musl-${arch}.path"
    fi

    if [[ -f "$staging_root/etc/ssl/certs/ca-certificates.crt" ]]; then
        install -Dm0644 "$staging_root/etc/ssl/certs/ca-certificates.crt" "$overlay_dir/etc/ssl/certs/ca-certificates.crt"
    fi
}

install_harness_files() {
    install -Dm0644 "$app_dir/harness/qwen-code-harness.mjs" "$overlay_dir/usr/bin/qwen-code-harness.mjs"
    install -Dm0755 "$app_dir/harness/qwen-code-guest-runner.sh" "$overlay_dir/usr/bin/qwen-code-guest-runner.sh"
}

read_ext4_capacity() {
    local img="$1"
    local info
    info="$(LC_ALL=C dumpe2fs -h "$img" 2>/dev/null)"
    EXT4_BLOCK_SIZE="$(printf '%s\n' "$info" | awk -F: '/^Block size:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    EXT4_FREE_BLOCKS="$(printf '%s\n' "$info" | awk -F: '/^Free blocks:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    EXT4_FREE_INODES="$(printf '%s\n' "$info" | awk -F: '/^Free inodes:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    EXT4_TOTAL_BLOCKS="$(printf '%s\n' "$info" | awk -F: '/^Block count:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    EXT4_TOTAL_INODES="$(printf '%s\n' "$info" | awk -F: '/^Inode count:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    EXT4_BLOCKS_PER_GROUP="$(printf '%s\n' "$info" | awk -F: '/^Blocks per group:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    EXT4_INODES_PER_GROUP="$(printf '%s\n' "$info" | awk -F: '/^Inodes per group:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    [[ -n "$EXT4_BLOCK_SIZE" && -n "$EXT4_FREE_BLOCKS" && -n "$EXT4_FREE_INODES" && -n "$EXT4_TOTAL_BLOCKS" && -n "$EXT4_TOTAL_INODES" && -n "$EXT4_BLOCKS_PER_GROUP" && -n "$EXT4_INODES_PER_GROUP" ]] || {
        echo "error: failed to read ext4 capacity from $img" >&2
        exit 1
    }
}

ensure_rootfs_capacity() {
    local overlay_bytes overlay_inodes required_bytes required_inodes free_bytes
    overlay_bytes="$(du -sb "$overlay_dir" | awk '{print $1}')"
    overlay_inodes="$(find "$overlay_dir" | wc -l | awk '{print $1}')"
    # Reserve 256 MiB and 4096 inodes for ext4 metadata and in-guest runtime scratch.
    required_bytes=$((overlay_bytes + 256 * 1024 * 1024))
    required_inodes=$((overlay_inodes + 4096))

    local attempt
    for attempt in 1 2 3; do
        read_ext4_capacity "$rootfs_img"
        free_bytes=$((EXT4_BLOCK_SIZE * EXT4_FREE_BLOCKS))

        if [[ "$free_bytes" -ge "$required_bytes" && "$EXT4_FREE_INODES" -ge "$required_inodes" ]]; then
            if [[ "$attempt" -eq 1 ]]; then
                echo "prebuild: rootfs free space ($((free_bytes / 1048576)) MiB, ${EXT4_FREE_INODES} inodes) is sufficient for overlay ($((overlay_bytes / 1048576)) MiB, ${overlay_inodes} entries); skipping resize"
            else
                echo "prebuild: rootfs resized successfully (free=$((free_bytes / 1048576)) MiB, ${EXT4_FREE_INODES} inodes)"
            fi
            return 0
        fi

        local grow_bytes_mib=0 grow_inodes_mib=0 grow_mib e2fsck_rc=0
        if [[ "$free_bytes" -lt "$required_bytes" ]]; then
            grow_bytes_mib=$(((required_bytes - free_bytes + 64 * 1024 * 1024) / (1024 * 1024)))
        fi
        if [[ "$EXT4_FREE_INODES" -lt "$required_inodes" ]]; then
            # ext4 allocates new inodes in whole block groups. Fill any partial
            # tail group plus the required number of full new block groups.
            local missing_inodes=$((required_inodes - EXT4_FREE_INODES))
            local new_groups=$(((missing_inodes + EXT4_INODES_PER_GROUP - 1) / EXT4_INODES_PER_GROUP))
            local rem_blocks=$((EXT4_TOTAL_BLOCKS % EXT4_BLOCKS_PER_GROUP))
            local pad_blocks=0
            if [[ "$rem_blocks" -gt 0 ]]; then
                pad_blocks=$((EXT4_BLOCKS_PER_GROUP - rem_blocks))
            fi
            local total_add_blocks=$((pad_blocks + new_groups * EXT4_BLOCKS_PER_GROUP + 1024))
            local add_bytes=$((total_add_blocks * EXT4_BLOCK_SIZE))
            grow_inodes_mib=$(((add_bytes + 1048575) / 1048576))
        fi
        grow_mib="$grow_bytes_mib"
        if [[ "$grow_inodes_mib" -gt "$grow_mib" ]]; then
            grow_mib="$grow_inodes_mib"
        fi
        [[ "$grow_mib" -gt 0 ]] || grow_mib=64

        echo "prebuild: growing per-run rootfs by +${grow_mib}M (attempt ${attempt}, free=$((free_bytes / 1048576)) MiB/${EXT4_FREE_INODES} inodes, overlay=$((overlay_bytes / 1048576)) MiB/${overlay_inodes} entries)..."
        truncate -s "+${grow_mib}M" "$rootfs_img"
        e2fsck -f -y "$rootfs_img" || e2fsck_rc=$?
        if [[ "$e2fsck_rc" -gt 1 ]]; then
            echo "error: e2fsck failed on $rootfs_img with code $e2fsck_rc" >&2
            exit "$e2fsck_rc"
        fi
        resize2fs "$rootfs_img"
    done

    read_ext4_capacity "$rootfs_img"
    free_bytes=$((EXT4_BLOCK_SIZE * EXT4_FREE_BLOCKS))
    if [[ "$free_bytes" -lt "$required_bytes" || "$EXT4_FREE_INODES" -lt "$required_inodes" ]]; then
        echo "error: rootfs capacity still insufficient after resize (free=$((free_bytes / 1048576)) MiB/${EXT4_FREE_INODES} inodes, need $((required_bytes / 1048576)) MiB/${required_inodes} inodes)" >&2
        exit 1
    fi
}

main() {
    ensure_host_tools
    if [[ "${QWEN_PREBUILD_ONLY_CAPACITY_CHECK:-0}" = "1" ]]; then
        ensure_rootfs_capacity
        return 0
    fi
    if [[ "${QWEN_PREBUILD_ONLY_BUNDLE:-0}" = "1" ]]; then
        prepare_qwen_bundle
        return 0
    fi
    prepare_qwen_bundle
    prepare_guest_runtime
    install_harness_files
    ensure_rootfs_capacity
    echo "prebuild: qwen-code ${QWEN_VERSION} overlay ready in $overlay_dir"
}

main "$@"
