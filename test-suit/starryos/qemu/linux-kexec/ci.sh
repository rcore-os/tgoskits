#!/usr/bin/env bash
# Build the pinned Linux payload for the Linux -> StarryOS kexec case.
set -euo pipefail

if [[ $# != 1 ]]; then
    echo "Usage: $0 <aarch64|riscv64>" >&2
    exit 2
fi
case_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$case_dir/arch.sh" "$1"
if [[ -n ${TGOS_LINUX_KEXEC_IMAGE:-} ]]; then
    exec bash "$case_dir/run.sh" "$arch" "$TGOS_LINUX_KEXEC_IMAGE"
fi

linux_version=7.1
linux_sha256=691f44797fbe790dc8a321604c927087526ad27b6d649925d60f8eed0a2564a0
linux_config="$case_dir/$config"
config_hash=$(sha256sum < "$linux_config")
cache=${RUNNER_TEMP:-${XDG_CACHE_HOME:-$HOME/.cache}}/tgos-linux-kexec
mkdir -p "$cache"
cache=$(realpath -- "$cache")
linux_image="$cache/Image-$linux_version-$arch-${config_hash%% *}"

# Only verified archives are shared. Concurrent builds extract private trees.
fetch() {
    local url=$1 digest=$2 archive="$cache/${1##*/}"
    if [[ -f $archive ]] && printf '%s  %s\n' "$digest" "$archive" | sha256sum --check; then
        return
    fi
    curl -fsSL --retry 3 --connect-timeout 15 --max-time 900 "$url" -o "$work/download"
    printf '%s  %s\n' "$digest" "$work/download" | sha256sum --check
    mv -- "$work/download" "$archive"
}

prepare_bc() {
    if [[ -z ${TGOS_FORCE_BC_FALLBACK:-} ]] && command -v bc >/dev/null; then
        return
    fi
    local version=1.07.1
    echo "building GNU bc $version"
    fetch "https://ftp.gnu.org/gnu/bc/bc-$version.tar.gz" \
        62adfca89b0a1c0164c2cdca59ca210c1d44c3ffc46daf9931cf4942664cb02a
    tar -xzf "$cache/bc-$version.tar.gz" -C "$work"
    (
        cd "$work/bc-$version"
        ./configure --quiet
        make -s -C lib
        if ! command -v ed >/dev/null; then
            # Older CI images lack ed. Wrap fbc output as a C initializer.
            cat > bc/fix-libmath_h <<'EOF'
#!/bin/sh
set -e
sed -i '$d; s/.*/"&",/; 1s/^/{/' libmath.h
sed -i '$s/,$/,0}/' libmath.h
EOF
        fi
        make -s -C bc bc
    )
    export PATH="$work/bc-$version/bc:$PATH"
}

if [[ ! -s $linux_image || -n ${TGOS_FORCE_BC_FALLBACK:-} ]]; then
    work=$(mktemp -d "$cache/$arch.XXXXXXXX")
    trap 'rm -rf -- "$work"' EXIT
    archive="linux-$linux_version.tar.xz"
    fetch "https://cdn.kernel.org/pub/linux/kernel/v${linux_version%%.*}.x/$archive" "$linux_sha256"
    tar -xJf "$cache/$archive" -C "$work"
    prepare_bc

    echo "building Linux $linux_version $arch Image with $(command -v bc)"
    build="$work/build"
    kbuild=(make -s -C "$work/linux-$linux_version" O="$build" ARCH="$linux_arch" CROSS_COMPILE="$cross_compile")
    "${kbuild[@]}" KCONFIG_ALLCONFIG="$linux_config" allnoconfig
    grep -qx 'CONFIG_KEXEC_FILE=y' "$build/.config" || {
        echo "$config did not enable CONFIG_KEXEC_FILE" >&2
        exit 1
    }
    "${kbuild[@]}" -j"$(nproc)" Image
    # Publish only the completed Image, never an intermediate Kbuild target.
    image="$build/arch/$linux_arch/boot/Image"
    if [[ ! -s $image ]]; then
        echo "Missing Linux Image: $image" >&2
        exit 1
    fi
    mv -- "$image" "$linux_image"
fi
bash "$case_dir/run.sh" "$arch" "$linux_image"
