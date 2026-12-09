#!/usr/bin/env bash
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
asset_dir="$workspace/target/deepseek/assets"
build_dir="$workspace/target/deepseek/build"
src_dir="$build_dir/deepseek-tui"
repo="https://github.com/Hmbown/DeepSeek-TUI.git"
tag="v0.8.18"

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: required command not found: $1" >&2
        exit 1
    fi
}

need_cmd install

rust_musl_target="x86_64-unknown-linux-musl"
# Match Dockerfile.build for the dependencies locked by DeepSeek TUI v0.8.18.
rust_toolchain="nightly-2026-04-27"

ensure_rust_musl_target() {
    need_cmd rustup

    if rustup target list --installed --toolchain "$rust_toolchain" 2>/dev/null |
        grep -Fxq "$rust_musl_target"; then
        return
    fi

    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: prepared container needs $rust_toolchain with target $rust_musl_target" >&2
        exit 1
    fi
    rustup toolchain install "$rust_toolchain" --profile minimal --target "$rust_musl_target"
}

if [ -x "$asset_dir/deepseek" ] && [ -x "$asset_dir/deepseek-tui" ]; then
    echo "DeepSeek TUI assets already staged in $asset_dir"
    file "$asset_dir/deepseek" 2>/dev/null | head -1
    ls -lh "$asset_dir/deepseek"
    exit 0
fi

mkdir -p "$asset_dir" "$src_dir"

docker_build() {
    local script_dir
    script_dir="$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")"
    echo "Building deepseek $tag in Docker (Alpine + musl)..."
    docker build --network host \
        -f "$script_dir/Dockerfile.build" \
        -t deepseek-tui-builder \
        "$workspace" 2>&1
    echo ""
    echo "Extracting binaries and shared libraries..."
    local container
    container="$(docker create --network none deepseek-tui-builder)"
    trap 'docker rm -f "$container" >/dev/null 2>&1 || true' RETURN

    docker cp "$container:/deepseek" "$asset_dir/deepseek"
    docker cp "$container:/deepseek-tui" "$asset_dir/deepseek-tui"
    chmod 0755 "$asset_dir/deepseek" "$asset_dir/deepseek-tui"

    mkdir -p "$asset_dir/lib"
    docker cp "$container:/usr/lib/." "$asset_dir/lib/" 2>/dev/null || true
    docker rm -f "$container" >/dev/null
    trap - RETURN

    echo ""
    file "$asset_dir/deepseek" 2>/dev/null || true
    LD_LIBRARY_PATH="$asset_dir/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" "$asset_dir/deepseek" --version 2>/dev/null || echo "(version check skipped — musl binary needs musl host)"
    echo ""
    echo "DeepSeek TUI assets ready in $asset_dir"
    ls -lh "$asset_dir/"
    exit 0
}

prepare_dbus_sysroot() {
    local sysroot="$1" package checksum archive
    local alpine_main="${ALPINE_CDN:-https://dl-cdn.alpinelinux.org/alpine}/v3.23/main/x86_64"

    mkdir -p "$sysroot"
    # Use matching Alpine packages and verify the bytes before extracting them.
    while read -r package checksum; do
        archive="$sysroot/$package"
        if [[ ! -f "$archive" ]] || ! printf '%s  %s\n' "$checksum" "$archive" | sha256sum --check --status; then
            curl --fail --silent --show-error --location --retry 2 \
                "$alpine_main/$package" --output "$archive.tmp"
            printf '%s  %s\n' "$checksum" "$archive.tmp" | sha256sum --check
            mv -f "$archive.tmp" "$archive"
        fi
        tar --warning=no-unknown-keyword -xzf "$archive" -C "$sysroot" usr
    done <<'PACKAGES'
dbus-dev-1.16.6-r0.apk d1fdd7938a600a5e561444cfc832e645458e0d21db461b9062b160c4bd708f8a
dbus-libs-1.16.6-r0.apk 3cafdaf4a106d502c11c5a3c9571be91a931637753507d5f28a9481207ebf7fa
PACKAGES
}

direct_build() (
    need_cmd git
    need_cmd cargo
    need_cmd rustc
    need_cmd strip
    need_cmd flock
    need_cmd pkg-config
    need_cmd curl
    need_cmd sha256sum
    need_cmd tar
    need_cmd x86_64-linux-musl-gcc

    # Source, sysroot and staged binaries are shared by all runs in this checkout.
    exec 9>"$build_dir/prepare-assets.lock"
    flock 9
    if [[ -x "$asset_dir/deepseek" && -x "$asset_dir/deepseek-tui" ]]; then
        echo "DeepSeek TUI assets already staged in $asset_dir"
        return
    fi

    if [[ ! -d "$src_dir/.git" ]]; then
        git clone --depth 1 --branch "$tag" "$repo" "$src_dir"
    elif ! git -C "$src_dir" show-ref --verify --quiet "refs/tags/$tag"; then
        git -C "$src_dir" fetch --depth 1 origin "tag" "$tag"
    fi
    git -C "$src_dir" checkout --detach --force "refs/tags/$tag"
    cd "$src_dir"
    ensure_rust_musl_target

    local sysroot="$build_dir/alpine-v3.23-dbus" gcc_runtime rust_linker
    prepare_dbus_sysroot "$sysroot"
    gcc_runtime="$(x86_64-linux-musl-gcc -print-file-name=libgcc_s.so.1)"
    if [[ ! -f "$gcc_runtime" ]]; then
        echo "error: the musl cross toolchain is missing libgcc_s.so.1" >&2
        exit 1
    fi

    export PKG_CONFIG_SYSROOT_DIR_x86_64_unknown_linux_musl="$sysroot"
    export PKG_CONFIG_LIBDIR_x86_64_unknown_linux_musl="$sysroot/usr/lib/pkgconfig"
    export PKG_CONFIG_PATH_x86_64_unknown_linux_musl=''
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc
    export CC_x86_64_unknown_linux_musl=x86_64-linux-musl-gcc
    # Alpine's D-Bus is a shared library with RELR relocations. Use the Rust
    # toolchain's LLD even when the musl GCC toolchain bundles an older ld.
    rust_linker="$(rustc +"$rust_toolchain" --print target-libdir)/../bin/gcc-ld"
    local rust_flags="${RUSTFLAGS:-}"
    rust_flags="${CARGO_ENCODED_RUSTFLAGS-${rust_flags// /$'\x1f'}}"
    local -a link_flags=(-Ctarget-feature=-crt-static "-Clink-arg=-B$rust_linker" -Clink-arg=-fuse-ld=lld)
    local encoded_link_flags
    encoded_link_flags="$(IFS=$'\x1f'; printf '%s' "${link_flags[*]}")"
    export CARGO_ENCODED_RUSTFLAGS="${rust_flags:+$rust_flags$'\x1f'}$encoded_link_flags"

    echo "Building DeepSeek TUI $tag with the Alpine musl D-Bus sysroot..."
    cargo +"$rust_toolchain" build --release --locked --target "$rust_musl_target" \
        --target-dir "$src_dir/target" --bin deepseek --bin deepseek-tui

    local output="$src_dir/target/$rust_musl_target/release"
    strip "$output/deepseek" "$output/deepseek-tui"
    install -Dm0644 "$sysroot/usr/lib/libdbus-1.so.3" "$asset_dir/lib/libdbus-1.so.3"
    install -Dm0644 "$gcc_runtime" "$asset_dir/lib/libgcc_s.so.1"
    install -m 0755 "$output/deepseek" "$asset_dir/deepseek"
    install -m 0755 "$output/deepseek-tui" "$asset_dir/deepseek-tui"
    echo "DeepSeek TUI assets ready in $asset_dir"
)

if command -v docker >/dev/null 2>&1; then
    docker_build
else
    direct_build
fi
