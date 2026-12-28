#!/usr/bin/env bash
# Shared Node.js provisioning for Starry app overlays.

node_resolve_alpine_branch() {
    local major="${1:?}" env_name="${2:-NODE_MAJOR}"
    case "$major" in
        22) printf '%s\n' "v3.22" ;;
        24) printf '%s\n' "v3.23" ;;
        *)
            echo "prebuild: $env_name must be 22 or 24 (got '$major')" >&2
            return 2
            ;;
    esac
}

# Resolve the offline apk cache directory for a Node major.
# Versioned layout: <cache>/<arch>-node<major>. Node 22 keeps the legacy
# unversioned <cache>/<arch> fallback for pre-fetched v3.22 closures.
node_resolve_offline_apk_dir() {
    local cache_dir="${1:?}" arch="${2:?}" major="${3:?}"
    local versioned="$cache_dir/$arch-node$major"
    if [[ -d "$versioned" ]]; then
        printf '%s\n' "$versioned"
        return 0
    fi
    if [[ "$major" = "22" && -d "$cache_dir/$arch" ]]; then
        printf '%s\n' "$cache_dir/$arch"
        return 0
    fi
    return 1
}

node_verify_staged_binary() {
    local staging_root="${1:?}" arch="${2:?}" qemu_runner="${3:?}" node_major="${4:?}"
    [[ -x "$staging_root/usr/bin/node" ]] || { echo "prebuild: no /usr/bin/node after install" >&2; exit 4; }
    # Hard version gate: the staged Node binary must actually run and report
    # the requested major (instead of silently coming from a stale cache).
    # Fails fast on both probe failure and major mismatch.
    #
    # On a same-arch host, run the staged binary through its own musl loader
    # instead of qemu-user: no emulation is needed, and QEMU 8.2.2's x86_64
    # TCG internally SIGSEGVs on Node 24's V8 JIT.
    #
    # On cross-arch hosts the probe runs under qemu-user. It must be --jitless:
    # the version query needs no JIT, and disabling it avoids a QEMU user-mode
    # crash during V8 startup without changing how Node runs in the guest.
    local nodever="" loader="$staging_root/lib/ld-musl-${arch}.so.1"
    if [[ "$(uname -m)" = "$arch" && -x "$loader" ]]; then
        if ! nodever="$("$loader" --library-path "$staging_root/lib:$staging_root/usr/lib" \
            "$staging_root/usr/bin/node" -p 'process.versions.node')"; then
            echo "prebuild: Node version probe failed" >&2
            exit 5
        fi
    else
        if ! nodever="$(QEMU_LD_PREFIX="$staging_root" "$qemu_runner" -L "$staging_root" \
            "$staging_root/usr/bin/node" --jitless -p 'process.versions.node')"; then
            echo "prebuild: Node version probe failed" >&2
            exit 5
        fi
    fi
    case "$nodever" in
        "$node_major".*) echo "prebuild: provisioned node v$nodever" ;;
        *) echo "prebuild: need Node $node_major but got '$nodever'" >&2; exit 5 ;;
    esac
}

# Prepare the Alpine runtime in the app runner's scratch root, not in its image.
node_prepare_runtime() {
    local arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
    local base_rootfs="${STARRY_ROOTFS:?prebuild: STARRY_ROOTFS required}"
    local staging_root="${STARRY_STAGING_ROOT:?prebuild: STARRY_STAGING_ROOT required}"
    local node_major="$1" with_bash="$2"
    local alpine_branch qemu_runner apk_cache
    alpine_branch="$(node_resolve_alpine_branch "$node_major" "$3")"
    qemu_runner="$(node_find_qemu_runner "$arch")"
    apk_cache="${NODE_APK_CACHE:-${NODE_DL_ROOT:-$4/download}/nodejs-apks}"

    node_ensure_host_tools
    node_extract_base_rootfs "$base_rootfs" "$staging_root"
    node_install_runtime "$staging_root" "$arch" "$node_major" "$alpine_branch" \
        "$with_bash" "$qemu_runner" "$apk_cache"
    node_verify_staged_binary "$staging_root" "$arch" "$qemu_runner" "$node_major"
}

node_stage_runtime() {
    local arch="${STARRY_ARCH:?}" staging_root="${STARRY_STAGING_ROOT:?}"
    local overlay_dir="${STARRY_OVERLAY_DIR:?}" with_bash="$1"
    node_copy_to_overlay "$staging_root" "$overlay_dir" /usr/bin/node 0755
    node_copy_so_closure "$staging_root" "$overlay_dir" /usr/bin/node
    if [[ "$with_bash" == 1 ]]; then
        node_copy_to_overlay "$staging_root" "$overlay_dir" /bin/bash 0755
        node_copy_so_closure "$staging_root" "$overlay_dir" /bin/bash
    fi

    # Stage the ELF program interpreter (musl dynamic loader) under its REAL name.
    # DT_NEEDED only names libc.musl-<arch>.so.1 (a symlink to ld-musl-<arch>.so.1),
    # so the shared-library closure alone leaves the interpreter path the ELF requests
    # (/lib/ld-musl-<arch>.so.1) missing. Copy the resolved loader to both names.
    local interp
    interp="$(readelf -l "$staging_root/usr/bin/node" 2>/dev/null \
        | sed -n 's/.*program interpreter: \(.*\)\]/\1/p' | tr -d ' ')"
    if [[ -n "$interp" && -e "$staging_root$interp" ]]; then
        local real="$interp"
        [[ -L "$staging_root$interp" ]] && real="$(readlink -f "$staging_root$interp")" \
            && real="${real#$staging_root}"
        install -Dm0755 "$staging_root$real" "$overlay_dir$interp"
    fi

    # ICU data table (icu-data-full): node was compiled with a hard-coded archive
    # path under /usr/share/icu/<ver>/icudt*.dat — copy the whole tree so Intl.*
    # and toLocaleString work (the stub in icu-libs is data-less).
    if [[ -d "$staging_root/usr/share/icu" ]]; then
        mkdir -p "$overlay_dir/usr/share/icu"
        cp -a "$staging_root/usr/share/icu/." "$overlay_dir/usr/share/icu/"
    fi
    # musl loader search path (so the .so closure resolves at runtime).
    if [[ -f "$staging_root/etc/ld-musl-${arch}.path" ]]; then
        install -Dm0644 "$staging_root/etc/ld-musl-${arch}.path" \
            "$overlay_dir/etc/ld-musl-${arch}.path"
    else
        mkdir -p "$overlay_dir/etc"
        printf '/lib\n/usr/lib\n/usr/local/lib\n' > "$overlay_dir/etc/ld-musl-${arch}.path"
    fi
}

node_qemu_runner_candidates() {
    local arch="$1"
    case "$arch" in
        aarch64)     printf '%s\n' qemu-aarch64-static qemu-aarch64 ;;
        riscv64)     printf '%s\n' qemu-riscv64-static qemu-riscv64 ;;
        x86_64)      printf '%s\n' qemu-x86_64-static qemu-x86_64 ;;
        loongarch64) printf '%s\n' qemu-loongarch64-static qemu-loongarch64 ;;
        *) echo "prebuild: unsupported arch: $arch" >&2; exit 1 ;;
    esac
}

node_find_qemu_runner() {
    local arch="$1" candidate
    while IFS= read -r candidate; do
        if command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
    done < <(node_qemu_runner_candidates "$arch")

    echo "prebuild: missing qemu-user runner for arch $arch; tried: $(node_qemu_runner_candidates "$arch" | paste -sd ', ' -)" >&2
    exit 1
}

node_ensure_host_tools() {
    local missing=()
    command -v debugfs    >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v readelf    >/dev/null 2>&1 || missing+=(binutils)
    if [[ ${#missing[@]} -gt 0 ]]; then
        if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
            echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
            exit 1
        fi

        if command -v apt-get >/dev/null 2>&1; then
            echo "prebuild: installing host tools: ${missing[*]}"
            apt-get update && apt-get install -y --no-install-recommends "${missing[@]}"
        else
            echo "prebuild: missing host tools and no apt-get: ${missing[*]}" >&2
            exit 1
        fi
    fi
}

node_extract_base_rootfs() {
    local base_rootfs="$1" staging_root="$2"
    rm -rf "$staging_root"
    mkdir -p "$staging_root"
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null 2>&1
    [[ -x "$staging_root/sbin/apk" ]] || { echo "prebuild: base rootfs has no apk" >&2; exit 2; }
}

# Install nodejs + icu-data-full + their runtime closure into the staging tree.
# Try the network first (apk add from v3.23 main+community); on failure, fall back
# to the pre-fetched offline apk cache by unpacking each .apk over the tree.
node_install_runtime() {
    local staging_root="$1" arch="$2" node_major="$3" alpine_branch="$4"
    local with_bash="$5" qemu_runner="$6" apk_cache="$7"
    local -a packages=(nodejs icu-data-full)
    if [[ "$with_bash" == 1 ]]; then
        packages+=(bash)
    fi
    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true
    local repo="https://dl-cdn.alpinelinux.org/alpine"
    printf '%s/%s/main\n%s/%s/community\n' "$repo" "$alpine_branch" "$repo" "$alpine_branch" \
        > "$staging_root/etc/apk/repositories"
    echo "prebuild: apk add ${packages[*]} (Node $node_major LTS) from Alpine $alpine_branch via $qemu_runner..."
    if QEMU_LD_PREFIX="$staging_root" \
       LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
        "$qemu_runner" -L "$staging_root" \
            "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$staging_root/etc/apk/repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --update-cache --no-progress --no-scripts \
            add "${packages[@]}"
    then
        echo "prebuild: provisioned nodejs via network apk"
    else
        echo "prebuild: network apk failed; falling back to offline apk cache for Node $node_major ($alpine_branch)"
        node_install_runtime_offline "$staging_root" "$arch" "$node_major" \
            "$alpine_branch" "$with_bash" "$apk_cache"
    fi
}

# Offline path: unpack the pre-fetched v3.23/main closure apks over the staging
# tree (each apk is a gzip-tar whose payload expands under /usr,/lib). Excludes
# apk metadata members. Mirrors the documented prep-nodejs-rootfs injection.
node_install_runtime_offline() {
    local staging_root="$1" arch="$2" node_major="$3" alpine_branch="$4"
    local with_bash="$5" apk_cache="$6"
    local dir
    if ! dir="$(node_resolve_offline_apk_dir "$apk_cache" "$arch" "$node_major")"; then
        local hint="$apk_cache/$arch-node$node_major"
        [[ "$node_major" = "22" ]] && hint="$hint (or legacy $apk_cache/$arch)"
        echo "prebuild: offline apk cache for Node $node_major ($alpine_branch) missing: expected $hint" >&2
        exit 3
    fi
    local apks=(
        musl libgcc "libstdc++" zlib zstd-libs brotli-libs c-ares nghttp2-libs
        ada-libs simdjson simdutf sqlite-libs libcrypto3 libssl3 ca-certificates
        icu-libs icu-data-full nodejs
    )
    if [[ "$with_bash" == 1 ]]; then
        apks+=(ncurses-terminfo-base ncurses-libs readline bash)
    fi
    local pkg f
    for pkg in "${apks[@]}"; do
        f="$(ls "$dir/${pkg}"-[0-9]*.apk 2>/dev/null | head -1 || true)"
        [[ -n "$f" ]] || { echo "prebuild: offline apk missing for '$pkg' in $dir" >&2; exit 3; }
        tar -xzf "$f" -C "$staging_root" \
            --exclude='.PKGINFO' --exclude='.SIGN.*' --exclude='.pre-install' \
            --exclude='.post-install' --exclude='.trigger' 2>/dev/null || true
    done
    echo "prebuild: provisioned nodejs offline from ${#apks[@]} apks"
}

node_copy_to_overlay() {
    local src="$1$3" dst="$2$3"
    [[ -e "$src" ]] || { echo "prebuild: missing $3 after install" >&2; exit 6; }
    [[ -L "$src" ]] && src="$(readlink -f "$src")"
    install -Dm"$4" "$src" "$dst"
}

# recursively copy the shared-library closure of an ELF into the overlay
node_copy_so_closure() {
    local staging_root="$1" overlay_dir="$2"
    shift 2
    local pending=("$@") seen=" " gp lib d
    while [[ ${#pending[@]} -gt 0 ]]; do
        gp="${pending[0]}"; pending=("${pending[@]:1}")
        [[ "$seen" == *" $gp "* ]] && continue
        seen+="$gp "
        while IFS= read -r lib; do
            for d in lib usr/lib usr/local/lib; do
                if [[ -e "$staging_root/$d/$lib" ]]; then
                    node_copy_to_overlay "$staging_root" "$overlay_dir" "/$d/$lib" 0644
                    pending+=("/$d/$lib")
                    break
                fi
            done
        done < <(readelf -d "$staging_root$gp" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')
    done
}
