#!/usr/bin/env bash
set -euo pipefail

host_os="$(uname -s)"
host_arch="$(uname -m)"
if [[ "$host_os" != "Linux" ]]; then
    echo "error: apps/starry/claude-code prebuild requires a Linux host to run staged Alpine apk (got ${host_os}/${host_arch})" >&2
    exit 1
fi

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:-x86_64}"
rootfs_img="${STARRY_ROOTFS:-}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
staging_root="${STARRY_STAGING_ROOT:-}"

CLAUDE_VERSION="2.1.331"
CLAUDE_SHA256="731c86a34566a159eafcf612ecbf2263f70e46519919dd078a0b6fda0d0241a9"
CLAUDE_URL="https://downloads.claude.ai/claude-code-releases/${CLAUDE_VERSION}/linux-x64-musl/claude"

asset_dir="$workspace/target/claude-code/assets/${CLAUDE_VERSION}"
apk_cache_root="$workspace/target/claude-code/apk-cache"
tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-claude-code.XXXXXX")"
own_staging=0
declare -A base_lib_sha256=()

cleanup() {
    rm -rf "$tmp_dir"
    if [[ "$own_staging" -eq 1 && -n "$staging_root" ]]; then
        chmod -R u+rwX "$staging_root" 2>/dev/null || true
        rm -rf "$staging_root"
    fi
}
trap cleanup EXIT INT TERM

if [[ "$arch" != "x86_64" ]]; then
    echo "error: apps/starry/claude-code currently supports x86_64 only (got $arch)" >&2
    exit 1
fi
[[ -n "$overlay_dir" ]] || { echo "error: STARRY_OVERLAY_DIR is required" >&2; exit 1; }
[[ -n "$rootfs_img" ]]  || { echo "error: STARRY_ROOTFS is required" >&2; exit 1; }

if [[ -z "$staging_root" ]]; then
    staging_root="$(mktemp -d "${TMPDIR:-/tmp}/starry-claude-staging.XXXXXX")"
    own_staging=1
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

ensure_host_tools() {
    local missing=()
    local cmd
    for cmd in cargo rustc curl sha256sum install readelf debugfs truncate e2fsck resize2fs dumpe2fs; do
        command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
    done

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

prepare_claude_binary() {
    local cached="$asset_dir/claude"
    mkdir -p "$asset_dir"
    if [[ -f "$cached" ]] && verify_sha256 "$CLAUDE_SHA256" "$cached"; then
        echo "prebuild: reusing cached claude $CLAUDE_VERSION (SHA-256 verified)"
    else
        echo "prebuild: downloading claude $CLAUDE_VERSION (linux-x64-musl)..."
        local tmp_bin="$tmp_dir/claude.download"
        curl -fsSL "$CLAUDE_URL" -o "$tmp_bin"
        if ! verify_sha256 "$CLAUDE_SHA256" "$tmp_bin"; then
            echo "error: SHA-256 mismatch for downloaded $CLAUDE_URL" >&2
            exit 1
        fi
        mv -f "$tmp_bin" "$cached"
    fi
    install -Dm0755 "$cached" "$overlay_dir/usr/local/bin/claude"
}

run_in_staging() {
    if [[ "$host_os" = "Linux" && "$host_arch" = "x86_64" ]]; then
        env -u LD_PRELOAD \
            SSL_CERT_FILE="$staging_root/etc/ssl/certs/ca-certificates.crt" \
            "$staging_root/lib/ld-musl-x86_64.so.1" \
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
                        copy_to_overlay "$gp_lib" 0644
                    fi
                    pending+=("$gp_lib")
                    break
                fi
            done
        done < <(LC_ALL=C readelf -d "$staging_root$resolved_gp" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')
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

extract_rootfs_to_staging() {
    local -a extract_cmd
    if host_requires_fakeroot; then
        if ! command -v fakeroot >/dev/null 2>&1; then
            echo "error: rootfs extraction without full host ownership privileges (EUID/uid_map/gid_map/CAP_CHOWN) requires fakeroot" >&2
            exit 1
        fi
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
    for req in sbin/apk etc/apk lib usr/lib usr/bin; do
        if [[ ! -e "$staging_root/$req" && ! -L "$staging_root/$req" ]]; then
            echo "error: extracted staging rootfs missing required path: $req" >&2
            exit 1
        fi
    done
    [[ -x "$staging_root/sbin/apk" ]] || { echo "error: base rootfs missing /sbin/apk" >&2; exit 1; }
}

prepare_guest_tools() {
    chmod -R u+rwX "$staging_root" 2>/dev/null || true
    rm -rf "$staging_root"
    mkdir -p "$staging_root"
    extract_rootfs_to_staging
    validate_staging_extraction

    local alpine_branch apk_cache_dir
    alpine_branch="$(detect_alpine_branch)"
    apk_cache_dir="${apk_cache_root}/${arch}-${alpine_branch}"
    mkdir -p "$apk_cache_dir"

    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true
    if [[ ! -s "$staging_root/etc/apk/repositories" ]]; then
        mkdir -p "$staging_root/etc/apk"
        printf "https://dl-cdn.alpinelinux.org/alpine/%s/main\nhttps://dl-cdn.alpinelinux.org/alpine/%s/community\n" \
            "$alpine_branch" "$alpine_branch" > "$staging_root/etc/apk/repositories"
    fi

    snapshot_base_libs

    local -a apk_args=(
        add
        --root "$staging_root"
        --repositories-file "$staging_root/etc/apk/repositories"
        --keys-dir "$staging_root/etc/apk/keys"
        --cache-dir "$apk_cache_dir"
        --no-scripts
    )
    local -a pkgs=(bash ripgrep curl)

    echo "prebuild: installing Alpine ${alpine_branch} bash ripgrep curl (cache: $apk_cache_dir)..."
    if compgen -G "$apk_cache_dir/*.apk" >/dev/null; then
        if run_in_staging "$staging_root/sbin/apk" "${apk_args[@]}" --no-network "${pkgs[@]}"; then
            echo "prebuild: installed guest tools from offline apk cache"
        else
            echo "prebuild: offline apk cache miss; fetching from Alpine repositories..." >&2
            run_in_staging "$staging_root/sbin/apk" "${apk_args[@]}" "${pkgs[@]}"
        fi
    else
        run_in_staging "$staging_root/sbin/apk" "${apk_args[@]}" "${pkgs[@]}"
    fi

    copy_to_overlay /bin/bash 0755
    copy_to_overlay /usr/bin/rg 0755
    copy_to_overlay /usr/bin/curl 0755
    copy_so_closure /bin/bash /usr/bin/rg /usr/bin/curl
}

build_runner() {
    echo "prebuild: building claude-code-runner (x86_64-unknown-linux-musl)..."
    (
        # Isolate the standalone guest runner from ambient host/kernel RUSTFLAGS
        # so host-arch flags cannot poison or shadow target-specific musl flags.
        unset CARGO_ENCODED_RUSTFLAGS RUSTFLAGS

        if [[ -z "${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-}" ]]; then
            local rustc_sysroot host_triple sysroot_lld
            rustc_sysroot="$(rustc --print sysroot)"
            host_triple="$(rustc -vV | awk '$1 == "host:" { print $2 }')"
            sysroot_lld="${rustc_sysroot}/lib/rustlib/${host_triple}/bin/rust-lld"

            # Prefer rustc's bundled rust-lld across all host architectures so
            # distro x86_64-linux-musl-gcc wrappers (e.g. Arch) cannot emit a
            # broken hybrid ELF with PT_INTERP=/lib/ld-musl-x86_64.so.1 + rcrt1.
            if [[ -x "$sysroot_lld" ]]; then
                export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot_lld"
                export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS:+${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS} }-C linker-flavor=ld.lld"
            elif command -v rust-lld >/dev/null 2>&1; then
                export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
                export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS:+${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS} }-C linker-flavor=ld.lld"
            elif [[ "$host_arch" != "x86_64" ]]; then
                if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
                    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc
                elif [[ -x /opt/x86_64-linux-musl-cross/bin/x86_64-linux-musl-gcc ]]; then
                    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=/opt/x86_64-linux-musl-cross/bin/x86_64-linux-musl-gcc
                else
                    echo "error: rust-lld or x86_64-linux-musl-gcc is required to link x86_64-unknown-linux-musl on $host_arch" >&2
                    exit 1
                fi
            fi
        fi
        cargo build \
            --release \
            --locked \
            --offline \
            --manifest-path "$app_dir/runner/Cargo.toml" \
            --target x86_64-unknown-linux-musl \
            --target-dir "$workspace/target/claude-code/runner-target"
    )
    local runner_bin="$workspace/target/claude-code/runner-target/x86_64-unknown-linux-musl/release/claude-code-runner"
    local phdrs
    phdrs="$(LC_ALL=C readelf -lW "$runner_bin")"
    if awk '$1 == "INTERP" { found = 1 } END { exit !found }' <<< "$phdrs"; then
        echo "error: claude-code-runner must be statically linked without PT_INTERP" >&2
        exit 1
    fi
    install -Dm0755 \
        "$runner_bin" \
        "$overlay_dir/usr/local/bin/claude-code-runner"
}

write_smoke_script() {
    mkdir -p "$overlay_dir/usr/bin"
    cat << 'SMOKE' > "$overlay_dir/usr/bin/claude-code-offline-smoke.sh"
#!/bin/sh
set -eu

L1_OK=0
L4_OK=0
WORK="/tmp/claude-l1-home"

cleanup() {
    rm -rf "$WORK"
    if [ "$L1_OK" -ne 1 ]; then
        echo "STARRY_CLAUDE_CODE_L1_FAILED"
    fi
    if [ "$L4_OK" -ne 1 ]; then
        echo "STARRY_CLAUDE_CODE_L4_FAILED"
    fi
}
trap cleanup EXIT INT TERM

mkdir -p "$WORK/probe"
export HOME="$WORK"
export PATH="/usr/local/bin:/usr/bin:/bin:/sbin"
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1
export DISABLE_ERROR_REPORTING=1

claude_ver="$(claude --version)"
echo "L1 claude --version: $claude_ver"
test "$claude_ver" = "2.1.331 (Claude Code)"

claude_help="$(claude --help)"
printf "%s\n" "$claude_help" | grep -q -- "--print"
printf "%s\n" "$claude_help" | grep -q -- "--bare"

bash_ver="$(bash --version | head -n 1)"
echo "L1 bash --version: $bash_ver"
printf "%s\n" "$bash_ver" | grep -q "GNU bash"
test "$(bash -lc 'echo bash_ok')" = "bash_ok"

rg_ver="$(rg --version | head -n 1)"
echo "L1 rg --version: $rg_ver"
printf "%s\n" "$rg_ver" | grep -q "ripgrep"
printf "hello\nSTARRY_RG_PROBE line2\n" > "$WORK/probe/sample.txt"
rg -n "STARRY_RG_PROBE" "$WORK/probe" | grep -q "sample.txt:2:STARRY_RG_PROBE"

curl_ver="$(curl --version | head -n 1)"
echo "L1 curl --version: $curl_ver"
printf "%s\n" "$curl_ver" | grep -q "^curl "

git_ver="$(git --version)"
echo "L1 git --version: $git_ver"
printf "%s\n" "$git_ver" | grep -q "git version"

gcc_ver="$(gcc --version | head -n 1)"
echo "L1 gcc --version: $gcc_ver"
printf "%s\n" "$gcc_ver" | grep -q "gcc"

L1_OK=1
echo "STARRY_CLAUDE_CODE_L1_PASSED"

/usr/local/bin/claude-code-runner l4
L4_OK=1
SMOKE
    chmod 0755 "$overlay_dir/usr/bin/claude-code-offline-smoke.sh"
}

ensure_rootfs_capacity() {
    local overlay_bytes required_bytes block_size free_blocks free_bytes
    overlay_bytes="$(du -sb "$overlay_dir" | awk '{print $1}')"
    # Reserve 256 MiB margin for filesystem metadata and in-guest temp workspace.
    required_bytes=$((overlay_bytes + 256 * 1024 * 1024))

    block_size="$(dumpe2fs -h "$rootfs_img" 2>/dev/null | awk -F: '/^Block size:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    free_blocks="$(dumpe2fs -h "$rootfs_img" 2>/dev/null | awk -F: '/^Free blocks:/ {gsub(/[^0-9]/, "", $2); print $2; exit}')"
    [[ -n "$block_size" && -n "$free_blocks" ]] || {
        echo "error: failed to read ext4 capacity from $rootfs_img" >&2
        exit 1
    }
    free_bytes=$((block_size * free_blocks))

    if [[ "$free_bytes" -ge "$required_bytes" ]]; then
        echo "prebuild: rootfs free space ($((free_bytes / 1048576)) MiB) is sufficient for overlay ($((overlay_bytes / 1048576)) MiB); skipping resize"
        return 0
    fi

    local grow_mib e2fsck_rc=0
    grow_mib=$(((required_bytes - free_bytes + 64 * 1024 * 1024) / (1024 * 1024)))
    echo "prebuild: growing per-run rootfs by +${grow_mib}M (free=$((free_bytes / 1048576)) MiB, overlay=$((overlay_bytes / 1048576)) MiB)..."
    truncate -s "+${grow_mib}M" "$rootfs_img"
    e2fsck -f -y "$rootfs_img" || e2fsck_rc=$?
    if [[ "$e2fsck_rc" -gt 1 ]]; then
        echo "error: e2fsck failed on $rootfs_img with code $e2fsck_rc" >&2
        exit "$e2fsck_rc"
    fi
    resize2fs "$rootfs_img"
}

install_online_session() {
    [[ -n "${CLAUDE_ONLINE_BASE:-}" ]] || return 0
    local model="${CLAUDE_ONLINE_MODEL:?}"
    [[ "$model" =~ ^[A-Za-z0-9._:/-]+$ ]] || { echo "error: unsupported CLAUDE_ONLINE_MODEL" >&2; exit 1; }
    [[ "$CLAUDE_ONLINE_BASE" =~ ^http://10\.0\.2\.2:[0-9]+/[0-9a-f]+$ ]] || {
        echo "error: CLAUDE_ONLINE_BASE must be the host relay URL" >&2
        exit 1
    }
    local lib="$overlay_dir/usr/libexec/claude-code"
    install -Dm0755 "$app_dir/online.sh" "$lib/online.sh"
    {
        printf 'base=%s\n' "$CLAUDE_ONLINE_BASE"
        printf 'model=%s\n' "$model"
    } > "$lib/session"
    # A QEMU success matcher is not used for online runs. Start once from the
    # console login shell of this temporary overlay, then power the guest off.
    install -Dm0644 /dev/stdin "$overlay_dir/etc/profile.d/claude-online.sh" <<'PROFILE'
if [ -t 0 ] && [ -f /usr/libexec/claude-code/session ]; then
    sh /usr/libexec/claude-code/online.sh || echo CLAUDE_ONLINE_FAILED
    /sbin/poweroff -f
fi
PROFILE
}

ensure_host_tools
prepare_claude_binary
prepare_guest_tools
build_runner
write_smoke_script
install_online_session
ensure_rootfs_capacity
echo "prebuild: claude-code L1+L4 overlay ready in $overlay_dir"
