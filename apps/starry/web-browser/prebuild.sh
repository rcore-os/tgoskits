#!/usr/bin/env bash
set -euo pipefail

# Assembles an Alpine rootfs overlay that runs the NetSurf web browser under a
# Weston (DRM backend + pixman software renderer) compositor on StarryOS. Reuses
# the exact Alpine-apk-over-qemu-user staging model proven by the qt-calc app;
# only the installed package set (NetSurf + GTK3 stack instead of Qt6) and the
# launched application differ.

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
arch="${STARRY_ARCH:-x86_64}"
base_rootfs="${STARRY_ROOTFS:-${STARRY_BASE_ROOTFS:-}}"
staging_root="${STARRY_STAGING_ROOT:-}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
# Reuse the qt-calc apk cache: weston/fonts/input libs are shared, so only the
# NetSurf + GTK3 packages are newly downloaded.
apk_cache="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}/target/qalc-apk-cache-${arch}"

# Debian ships the qemu-user binaries from qemu-user-static as qemu-<arch>-static;
# Ubuntu 26.04 ships the same statically linked binaries from qemu-user under the
# plain qemu-<arch> name. Either one runs the target apk, so accept both rather
# than demanding a package whose name is virtual on one of them.
qemu_user_bin() {
    local a="$1"
    if command -v "qemu-$a-static" >/dev/null 2>&1; then echo "qemu-$a-static"
    elif command -v "qemu-$a" >/dev/null 2>&1; then echo "qemu-$a"
    fi
}

require_env() {
    local name="$1"
    local value="$2"
    if [[ -z "$value" ]]; then
        echo "error: $name is required" >&2
        exit 1
    fi
}

ensure_host_packages() {
    local missing=()
    command -v debugfs >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v install >/dev/null 2>&1 || missing+=(coreutils)
    command -v readelf >/dev/null 2>&1 || missing+=(binutils)

    if [[ -z "$(qemu_user_bin "$arch")" ]]; then
        missing+=(qemu-user-static)
    fi

    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi

    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi

    if ! command -v apt-get >/dev/null 2>&1; then
        echo "error: missing required host packages and apt-get is unavailable: ${missing[*]}" >&2
        exit 1
    fi

    echo "installing missing host packages: ${missing[*]}"
    apt-get update
    apt-get install -y --no-install-recommends "${missing[@]}"
}

extract_base_rootfs() {
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null
}

resize_rootfs() {
    local img="$1"
    local target_mib="$2"
    local current_mib
    current_mib=$(stat --format=%s "$img" 2>/dev/null | awk '{print int($1/1048576)}')
    if [ "$current_mib" -ge "$target_mib" ]; then
        return
    fi
    local extra=$((target_mib - current_mib))
    echo "[browser prebuild] enlarging rootfs from ${current_mib}M to ${target_mib}M (+${extra}M)..."
    dd if=/dev/zero bs=1M count="$extra" >> "$img" 2>/dev/null
    # -y so a freshly extracted image that needs repair is fixed non-interactively;
    # without it resize2fs refuses with "run e2fsck -f first" and prebuild aborts.
    e2fsck -fy "$img" >/dev/null 2>&1 || true
    resize2fs "$img" >/dev/null
}

apk_add_with_retry() (
    local log status
    log=$(mktemp "$staging_root/.apk-stderr.XXXXXX") || return
    trap 'rm -f -- "$log"' EXIT

    if "$@" 2>"$log"; then
        cat "$log" >&2
        return
    else
        status=$?
    fi
    cat "$log" >&2
    # Retry only transient fetch failures; don't retry a bad signature, a
    # missing package, or an unrelated install error on its own.
    if ! grep -Ei 'HTTP (408|429|50[234])([:[:space:]]|$)|Connection (reset by peer|timed out)|Operation timed out|Temporary failure in name resolution' "$log" >/dev/null; then
        return "$status"
    fi
    echo "[browser prebuild] transient APK fetch failure; retrying once..." >&2
    sleep 2
    "$@"
)

install_packages() {
    local qemu_runner
    case "$arch" in
        aarch64|riscv64|x86_64|loongarch64) ;;
        *)           echo "error: unsupported arch: $arch" >&2; exit 1 ;;
    esac
    qemu_runner="$(qemu_user_bin "$arch")"

    if [[ -z "$qemu_runner" ]]; then
        echo "error: no qemu-user binary for $arch: neither qemu-$arch-static nor qemu-$arch" >&2
        exit 1
    fi

    if [[ -f /etc/resolv.conf ]]; then
        cp /etc/resolv.conf "$staging_root/etc/resolv.conf"
    fi

    mkdir -p "$apk_cache"

    # The runner has already selected the mirror and rewritten the image's
    # repositories (including its Alpine release). The image also ships a
    # working apk with libz; let apk resolve and verify packages itself.
    local repositories="$staging_root/etc/apk/repositories"
    [[ -s "$repositories" ]] \
        || { echo "error: APK repositories missing from staged Alpine image" >&2; exit 1; }

    echo "[browser prebuild] installing NetSurf + Weston via qemu-user apk..."
    apk_add_with_retry env \
        QEMU_LD_PREFIX="$staging_root" \
        LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
        "$qemu_runner" -L "$staging_root" \
            "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --cache-dir "$apk_cache" \
            --update-cache \
            --cache-predownload \
            --timeout 60 \
            --no-progress \
            --no-scripts \
            add weston weston-backend-drm weston-shell-desktop \
                netsurf ca-certificates busybox-extras \
                font-dejavu fontconfig \
                gsettings-desktop-schemas shared-mime-info \
                libinput libxkbcommon pixman xkeyboard-config \
                weston-clients netpbm

    # apk --no-scripts skipped the triggers that build GTK's runtime caches, so
    # build them with the host tools; the caches are architecture-independent.
    # GTK picks its icon decoder through the mime database, and an empty
    # GdkPixbuf loaders.cache would register no loaders, not even the built-in
    # PNG one, so the cache is removed rather than generated.
    rm -f "$staging_root/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"
    if command -v update-mime-database >/dev/null 2>&1; then
        echo "[browser prebuild] building shared-mime-info mime.cache (host)..."
        update-mime-database "$staging_root/usr/share/mime" >/dev/null 2>&1 \
            || { echo "[browser prebuild] update-mime-database failed" >&2; exit 1; }
    fi
    [[ -s "$staging_root/usr/share/mime/mime.cache" ]] \
        || { echo "[browser prebuild] mime.cache is missing; install shared-mime-info on the host" >&2; exit 1; }
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        for theme in Adwaita hicolor; do
            [[ -d "$staging_root/usr/share/icons/$theme" ]] || continue
            gtk-update-icon-cache -f -t "$staging_root/usr/share/icons/$theme" >/dev/null 2>&1 || true
        done
    fi
}

populate_overlay() {
    echo "[browser prebuild] copying usr/ tree from staging to overlay..."
    (cd "$staging_root" && find usr \( -type f -o -type l \) | while read -r rel; do
        local src="$staging_root/$rel"
        local target="$overlay_dir/$rel"
        mkdir -p "$(dirname "$target")"
        rm -f "$target" 2>/dev/null || true
        cp -d "$src" "$target" 2>/dev/null || true
    done)

    if [[ -d "$staging_root/lib" ]]; then
        echo "[browser prebuild] copying lib/ tree from staging to overlay..."
        (cd "$staging_root" && find lib \( -type f -o -type l \) | while read -r rel; do
            local src="$staging_root/$rel"
            local target="$overlay_dir/$rel"
            mkdir -p "$(dirname "$target")"
            rm -f "$target" 2>/dev/null || true
            cp -d "$src" "$target" 2>/dev/null || true
        done)
    fi

    # GTK + fontconfig runtime config. NetSurf is a GTK3 app and aborts
    # ("Cannot load default config file") without a fontconfig config. Under
    # apk --no-scripts the Alpine fontconfig config is not staged, and our usr/
    # + lib/ copy skips /etc, so carry the GTK config trees and synthesize a
    # minimal /etc/fonts/fonts.conf pointing at the bundled dejavu fonts.
    for sub in etc/gtk-3.0 etc/xdg etc/fonts; do
        if [[ -d "$staging_root/$sub" ]]; then
            (cd "$staging_root" && find "$sub" \( -type f -o -type l \) | while read -r rel; do
                mkdir -p "$overlay_dir/$(dirname "$rel")"
                cp -d "$staging_root/$rel" "$overlay_dir/$rel" 2>/dev/null || true
            done)
        fi
    done
    mkdir -p "$overlay_dir/etc/fonts" "$overlay_dir/var/cache/fontconfig"
    if [[ ! -f "$overlay_dir/etc/fonts/fonts.conf" ]]; then
        cat > "$overlay_dir/etc/fonts/fonts.conf" <<'FC'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>/usr/share/fonts</dir>
  <cachedir>/var/cache/fontconfig</cachedir>
  <cachedir>/tmp/fontconfig</cachedir>
</fontconfig>
FC
    fi

    # A self-contained local page so the first render does not depend on the
    # network; the test also attempts a real http fetch afterwards.
    install -Dm0644 "$app_dir/test.html" "$overlay_dir/usr/share/web-browser/test.html"
    install -Dm0644 "$app_dir/render-probe.css" "$overlay_dir/usr/share/web-browser/render-probe.css"
    # Serves test.html over loopback. A merged-/usr image ships it in usr/bin,
    # which the tree copy above already carried; older images keep it in bin/,
    # which that copy skips.
    if [[ -f "$staging_root/bin/busybox-extras" ]]; then
        install -Dm0755 "$staging_root/bin/busybox-extras" "$overlay_dir/usr/bin/busybox-extras"
    fi
    [[ -x "$overlay_dir/usr/bin/busybox-extras" ]] \
        || { echo "[browser prebuild] busybox-extras is missing from the staged tree" >&2; exit 1; }

    # Test script
    install -Dm0755 "$app_dir/test_browser.sh" "$overlay_dir/usr/bin/test-browser.sh"
}

require_env STARRY_ROOTFS "$base_rootfs"
require_env STARRY_STAGING_ROOT "$staging_root"
require_env STARRY_OVERLAY_DIR "$overlay_dir"

ensure_host_packages
resize_rootfs "$base_rootfs" 2560
extract_base_rootfs
install_packages
populate_overlay
