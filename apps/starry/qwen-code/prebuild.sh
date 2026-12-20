#!/usr/bin/env bash
# prebuild.sh - provision Node.js + @qwen-code/qwen-code for the StarryOS x86_64 guest.
#
# Model (mirrors node-lang / llvm22): extract the base Alpine rootfs into a staging
# tree, point apk at the matching Alpine branch, `apk add` the Node runtime and the
# CLI support tools INTO that tree via qemu-user-static, then copy exactly the files
# owned by the packages this transaction installed into the app overlay. The
# qwen-code npm tarball is pinned by version and verified by SHA-256.
#
# Env from the app runner: STARRY_ARCH, STARRY_ROOTFS (base alpine working copy),
# STARRY_STAGING_ROOT (scratch extraction tree), STARRY_OVERLAY_DIR, STARRY_APP_DIR.
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
base_rootfs="${STARRY_ROOTFS:?prebuild: STARRY_ROOTFS required}"
staging_root="${STARRY_STAGING_ROOT:?prebuild: STARRY_STAGING_ROOT required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"

QWEN_VERSION="${QWEN_CODE_VERSION:-0.30.6}"
QWEN_SHA256="cac81bc88cb8b262ae89eca119a332c28dd4e83870998294c4578dc1061f5a66"
QWEN_URL="https://registry.npmjs.org/@qwen-code/qwen-code/-/qwen-code-${QWEN_VERSION}.tgz"
QWEN_CACHE="${QWEN_CODE_CACHE:-$workspace/target/qwen-code}"
ALPINE_BRANCH="${QWEN_CODE_ALPINE_BRANCH:-v3.23}"
ALPINE_CDN="${ALPINE_CDN:-https://dl-cdn.alpinelinux.org/alpine}"
ROOTFS_SIZE="${QWEN_CODE_ROOTFS_SIZE:-4G}"

NODE_MAJOR=24
PKGS="nodejs icu-data-full bash ripgrep curl ca-certificates"

case "$arch" in
    x86_64) qemu_runner="qemu-x86_64-static" ;;
    *) echo "prebuild: unsupported arch: $arch (this app provisions x86_64 only)" >&2; exit 1 ;;
esac

ensure_host_tools() {
    local missing=()
    for c in debugfs resize2fs e2fsck truncate tar readelf sha256sum install curl "$qemu_runner"; do
        command -v "$c" >/dev/null 2>&1 || missing+=("$c")
    done
    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi
    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi
    if command -v apt-get >/dev/null 2>&1; then
        echo "prebuild: installing host tools: ${missing[*]}"
        apt-get update && apt-get install -y --no-install-recommends \
            e2fsprogs coreutils tar binutils curl qemu-user-static
    else
        echo "prebuild: missing host tools and no apt-get: ${missing[*]}" >&2
        exit 1
    fi
}

grow_rootfs() {
    [[ -f "$base_rootfs" ]] || { echo "prebuild: rootfs image missing: $base_rootfs" >&2; exit 2; }
    local before after
    before=$(stat -c %s "$base_rootfs")
    echo "prebuild: rootfs $base_rootfs is $((before / 1024 / 1024)) MiB; growing to $ROOTFS_SIZE"
    truncate -s "$ROOTFS_SIZE" "$base_rootfs"
    e2fsck -f -y "$base_rootfs" >/dev/null 2>&1 || true
    resize2fs "$base_rootfs" >/dev/null 2>&1
    after=$(stat -c %s "$base_rootfs")
    echo "prebuild: rootfs grown to $((after / 1024 / 1024)) MiB (fs resized)"
}

extract_base_rootfs() {
    rm -rf "$staging_root"; mkdir -p "$staging_root"
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null 2>&1
    [[ -x "$staging_root/sbin/apk" ]] || { echo "prebuild: base rootfs has no apk" >&2; exit 2; }
}

normalize_symlinks() {
    # qemu-user resolves ABSOLUTE symlink targets against the HOST root, so an alpine
    # `usr/lib/libz.so.1 -> /usr/lib/libz.so.1.3.2` dangles on a non-alpine build host.
    local link tgt rel
    while IFS= read -r link; do
        tgt="$(readlink "$link")"
        [[ "$tgt" == /* ]] || continue
        rel="$(realpath -m --relative-to="$(dirname "$link")" "$staging_root$tgt")"
        ln -sf "$rel" "$link"
    done < <(find "$staging_root/lib" "$staging_root/usr/lib" -type l 2>/dev/null)
}

qapk() {
    QEMU_LD_PREFIX="$staging_root" \
    LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
        "$qemu_runner" -L "$staging_root" "$staging_root/sbin/apk" --root "$staging_root" "$@"
}

install_packages() {
    normalize_symlinks
    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true
    printf '%s/%s/main\n%s/%s/community\n' \
        "$ALPINE_CDN" "$ALPINE_BRANCH" "$ALPINE_CDN" "$ALPINE_BRANCH" \
        > "$staging_root/etc/apk/repositories"
    echo "prebuild: apk add [$PKGS] ($ALPINE_BRANCH) via $qemu_runner ..."
    local apk_log="$staging_root/.qwen-apk.log"
    local attempt=1
    : > "$apk_log"
    while :; do
        if qapk --repositories-file "$staging_root/etc/apk/repositories" \
             --keys-dir "$staging_root/etc/apk/keys" \
             --update-cache --no-progress --no-scripts \
             add $PKGS 2>&1 | tee -a "$apk_log"; then
            break
        fi
        if [[ "$attempt" -ge 3 ]]; then
            echo "prebuild: apk add failed after $attempt attempts" >&2
            exit 3
        fi
        attempt=$((attempt + 1))
        echo "prebuild: apk add attempt $((attempt - 1)) failed; retrying ($attempt/3)"
        sleep 5
        rm -f "$staging_root/etc/apk/repositories.cache" 2>/dev/null || true
    done

    txn_pkgs=$(grep -oE '(Installing|Upgrading) [a-z0-9._+-]+' "$apk_log" | awk '{print $2}' | sort -u)
    [[ -n "$txn_pkgs" ]] || { echo "prebuild: empty apk transaction" >&2; exit 3; }
    echo "prebuild: transaction delta = $(echo "$txn_pkgs" | wc -w) package(s)"
}

verify_host_tools() {
    [[ -x "$staging_root/usr/bin/node" ]] || { echo "prebuild: no /usr/bin/node after install" >&2; exit 4; }
    local nodever loader="$staging_root/lib/ld-musl-${arch}.so.1"
    if [[ "$(uname -m)" = "$arch" && -x "$loader" ]]; then
        nodever="$("$loader" --library-path "$staging_root/lib:$staging_root/usr/lib" \
            "$staging_root/usr/bin/node" -p 'process.versions.node')"
    else
        nodever="$(QEMU_LD_PREFIX="$staging_root" "$qemu_runner" -L "$staging_root" \
            "$staging_root/usr/bin/node" --jitless -p 'process.versions.node')"
    fi
    case "$nodever" in
        "$NODE_MAJOR".*) echo "prebuild: provisioned node v$nodever" ;;
        *) echo "prebuild: need Node $NODE_MAJOR but got '$nodever'" >&2; exit 5 ;;
    esac
    [[ -x "$staging_root/bin/bash"     ]] || { echo "prebuild: missing /bin/bash after install" >&2; exit 4; }
    [[ -x "$staging_root/usr/bin/rg"   ]] || { echo "prebuild: missing /usr/bin/rg after install" >&2; exit 4; }
    [[ -x "$staging_root/usr/bin/curl" ]] || { echo "prebuild: missing /usr/bin/curl after install" >&2; exit 4; }
}

install_qwen_code() {
    mkdir -p "$QWEN_CACHE"
    local tarball="${QWEN_CODE_TARBALL:-$QWEN_CACHE/qwen-code-${QWEN_VERSION}.tgz}"
    local actual
    if [[ -f "$tarball" ]]; then
        actual="$(sha256sum < "$tarball")"; actual="${actual%% *}"
        [[ "$actual" == "$QWEN_SHA256" ]] || { echo "prebuild: cached tarball SHA-256 mismatch" >&2; exit 6; }
    else
        echo "prebuild: downloading $QWEN_URL"
        curl -fL --retry 3 --max-time 600 -o "$tarball.part" "$QWEN_URL"
        actual="$(sha256sum < "$tarball.part")"; actual="${actual%% *}"
        if [[ "$actual" != "$QWEN_SHA256" ]]; then
            echo "prebuild: tarball SHA-256 mismatch (expected $QWEN_SHA256, got $actual)" >&2
            rm -f "$tarball.part"
            exit 6
        fi
        mv -f "$tarball.part" "$tarball"
    fi
    echo "prebuild: qwen-code $QWEN_VERSION tarball verified"

    mkdir -p "$overlay_dir/usr/lib/qwen-code"
    tar -xzf "$tarball" -C "$overlay_dir/usr/lib/qwen-code" --strip-components=1
    [[ -f "$overlay_dir/usr/lib/qwen-code/cli-entry.js" ]] || { echo "prebuild: cli-entry.js missing in qwen package" >&2; exit 6; }
    chmod 0755 "$overlay_dir/usr/lib/qwen-code/cli-entry.js"
    install -Dm0755 /dev/stdin "$overlay_dir/usr/local/bin/qwen" <<'EOF'
#!/bin/sh
exec /usr/bin/node /usr/lib/qwen-code/cli-entry.js "$@"
EOF
    echo "prebuild: staged qwen-code $QWEN_VERSION into the overlay"
}

populate_overlay() {
    local filelist="$staging_root/.qwen-files.txt"
    awk -v pkgs="$txn_pkgs" '
        BEGIN { n = split(pkgs, a, "\n"); for (i = 1; i <= n; i++) if (a[i] != "") want[a[i]] = 1 }
        /^P:/ { cur = substr($0, 3); inpkg = (cur in want) ? 1 : 0; dir = "" }
        /^F:/ { if (inpkg) dir = substr($0, 3) }
        /^R:/ { if (inpkg) { f = substr($0, 3); print (dir == "") ? f : dir "/" f } }
    ' "$staging_root/lib/apk/db/installed" | sort -u > "$filelist"
    local n; n=$(wc -l < "$filelist")
    [[ "$n" -gt 0 ]] || { echo "prebuild: no files resolved for delta packages" >&2; exit 7; }
    echo "prebuild: copying $n node/tool file(s) into overlay"
    mkdir -p "$overlay_dir"
    tar -C "$staging_root" -cf - --no-recursion -T "$filelist" | tar -C "$overlay_dir" -xf -

    # musl loader search path so the copied .so closure resolves in the guest
    mkdir -p "$overlay_dir/etc"
    printf '/lib\n/usr/lib\n/usr/local/lib\n' > "$overlay_dir/etc/ld-musl-${arch}.path"

    # stage the harness and the guest entry point
    mkdir -p "$overlay_dir/usr/libexec/qwen-code"
    install -Dm0644 "$app_dir/harness/qwen-code-harness.mjs" \
        "$overlay_dir/usr/libexec/qwen-code/qwen-code-harness.mjs"
    install -Dm0755 "$app_dir/harness/run-qwen-code.sh" "$overlay_dir/usr/bin/run-qwen-code.sh"
    echo "prebuild: staged harness + runner; qwen-code overlay ready for $arch"
}

ensure_host_tools
grow_rootfs
extract_base_rootfs
install_packages
verify_host_tools
install_qwen_code
populate_overlay
