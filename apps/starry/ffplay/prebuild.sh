#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:-x86_64}"
rootfs="$(realpath -e "${STARRY_ROOTFS:?prebuild: STARRY_ROOTFS is required}")"
staging_root="${STARRY_STAGING_ROOT:?prebuild: STARRY_STAGING_ROOT is required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR is required}"
apk_cache="$workspace/target/ffplay-apk-cache"
qemu_runner="qemu-$arch-static"

for tool in debugfs fakeroot ffmpeg "$qemu_runner"; do
    command -v "$tool" >/dev/null || { echo "ffplay prebuild: missing host tool $tool" >&2; exit 1; }
done

stage_packages() {
    local installed_db="$staging_root/lib/apk/db/installed"
    local before="$staging_root/.ffplay-apk-before"
    local file_list="$staging_root/.ffplay-overlay-files"
    local repositories="$staging_root/.ffplay-apk-repositories"
    local mirror="${STARRY_APK_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}"

    fakeroot debugfs -R "rdump / \"$staging_root\"" "$rootfs" >/dev/null
    cp /etc/resolv.conf "$staging_root/etc/resolv.conf"
    mkdir -p "$apk_cache"

    # Keep the base image's Alpine branch, not its build-time mirror host.
    if [[ ! "$mirror" =~ ^https?://[^[:space:]/]+(/[^[:space:]]*)?$ ]]; then
        echo "ffplay prebuild: invalid STARRY_APK_MIRROR" >&2
        return 1
    fi
    awk -v mirror="${mirror%/}" '
        !/^[[:space:]]*#/ && match($0, /https?:\/\/[^[:space:]]+\/alpine\//) {
            $0 = substr($0, 1, RSTART - 1) mirror "/" substr($0, RSTART + RLENGTH)
        }
        { print }
    ' "$staging_root/etc/apk/repositories" > "$repositories"
    awk '/^P:/ { package = $0 } /^V:/ { print package, $0 }' "$installed_db" > "$before"
    env -u LD_LIBRARY_PATH "$qemu_runner" -L "$staging_root" "$staging_root/sbin/apk" \
        --root "$staging_root" \
        --repositories-file "$repositories" \
        --keys-dir "$staging_root/etc/apk/keys" \
        --cache-dir "$apk_cache" --update-cache --no-progress --no-scripts \
        add weston weston-backend-drm mesa-gbm mesa-egl mesa-gl mesa-gles mesa-dri-gallium \
            xkeyboard-config ffplay

    # Copy the APK transaction delta, including dlopen'd drivers and plugins.
    # Keep symlinks so Mesa driver aliases do not duplicate their libraries.
    awk '
        FILENAME == ARGV[1] { previous[$1] = $2; next }
        /^P:/ { package = $0; directory = ""; selected = 0 }
        /^V:/ { selected = previous[package] != $0 }
        selected && /^F:/ { directory = substr($0, 3) }
        selected && /^R:/ { print (directory == "" ? "" : directory "/") substr($0, 3) }
    ' "$before" "$installed_db" | sort -u > "$file_list"
    tar -C "$staging_root" -cf - --no-recursion --verbatim-files-from -T "$file_list" |
        tar -C "$overlay_dir" -xf -
}

grow_rootfs_for_overlay() {
    local mib=$((1024 * 1024)) overlay_bytes required_bytes free_bytes image_bytes size_mib
    # Count every path as the injector does; leave room for ext4 metadata and
    # guest scratch files in addition to the overlay payload.
    overlay_bytes=$(du --count-links -sb "$overlay_dir" | cut -f1)
    required_bytes=$((overlay_bytes + 64 * mib))
    free_bytes=$(LC_ALL=C debugfs -R stats "$rootfs" | awk '
        /^Block size:/ { size = $3 }
        /^Free blocks:/ { free = $3 }
        END {
            if (!size || free == "") exit 1
            printf "%.0f\n", size * free
        }
    ')
    if (( free_bytes < required_bytes )); then
        image_bytes=$(stat -c %s "$rootfs")
        size_mib=$(((image_bytes + required_bytes - free_bytes + mib - 1) / mib))
        echo "ffplay prebuild: growing the app rootfs to $size_mib MiB for the overlay"
        (cd "$workspace" && cargo xtask image resize "$rootfs" --size-mib "$size_mib")
    fi
}

stage_packages
install -Dm0755 "$app_dir/test_ffplay.sh" "$overlay_dir/usr/bin/test_ffplay.sh"
mkdir -p "$overlay_dir/usr/share"
ffmpeg -v error -nostdin -f lavfi -i testsrc2=size=320x180:rate=5 \
    -t 6 -an -c:v mpeg4 -pix_fmt yuv420p "$overlay_dir/usr/share/test.mp4"
grow_rootfs_for_overlay
