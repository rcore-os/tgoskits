#!/usr/bin/env bash
# Build the pinned arm64 Linux payload for the Linux -> StarryOS kexec case, then run it.
set -euo pipefail

case_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$case_dir/../../../.." && pwd)
cd -- "$repo_root"

linux_version=7.1
linux_sha256=691f44797fbe790dc8a321604c927087526ad27b6d649925d60f8eed0a2564a0
linux_config="$case_dir/linux-arm64.config"
grep -qx 'CONFIG_KEXEC_FILE=y' "$linux_config"

linux_image=${TGOS_LINUX_KEXEC_IMAGE:-}
if [[ -z $linux_image ]]; then
    work=${RUNNER_TEMP:-${TMPDIR:-/tmp}}/tgos-linux-kexec
    linux_src="$work/linux-$linux_version"
    linux_build="$work/build"
    linux_image="$linux_build/arch/arm64/boot/Image"

    if [[ ! -s $linux_image || $linux_config -nt $linux_image ]]; then
        mkdir -p "$work"
        tarball="$work/linux-$linux_version.tar.xz"
        if [[ ! -s $tarball ]]; then
            curl -fL --retry 3 --connect-timeout 15 --max-time 900 \
                "https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-$linux_version.tar.xz" \
                -o "$tarball"
        fi
        printf '%s  %s\n' "$linux_sha256" "$tarball" | sha256sum --check
        if [[ ! -d $linux_src ]]; then
            tar -xJf "$tarball" -C "$work"
        fi

        bc_bin=$(command -v bc || true)
        if [[ -n ${TGOS_FORCE_BC_FALLBACK:-} ]]; then
            bc_bin=
        fi
        if [[ -z $bc_bin ]]; then
            bc_bin="$work/bc-1.07.1/bc/bc"
        fi
        if [[ ! -x $bc_bin ]]; then
            bc_version=1.07.1
            bc_sha256=62adfca89b0a1c0164c2cdca59ca210c1d44c3ffc46daf9931cf4942664cb02a
            bc_src="$work/bc-$bc_version"
            bc_tarball="$work/bc-$bc_version.tar.gz"
            if [[ ! -s $bc_tarball ]]; then
                curl -fL --retry 3 --connect-timeout 15 --max-time 120 \
                    "https://ftp.gnu.org/gnu/bc/bc-$bc_version.tar.gz" \
                    -o "$bc_tarball"
            fi
            printf '%s  %s\n' "$bc_sha256" "$bc_tarball" | sha256sum --check
            if [[ ! -d $bc_src ]]; then
                tar -xzf "$bc_tarball" -C "$work"
            fi
            (
                cd "$bc_src"
                ./configure --prefix="$bc_src/prefix" >/dev/null
                make -C lib -j"$(nproc)" >/dev/null
                # Upstream bc wraps the generated libmath.h with ed. The prepared
                # CI image has neither ed nor bc, so apply the same wrapping with
                # awk when the upstream step is unavailable.
                make -C bc -j"$(nproc)" libmath.h >/dev/null 2>&1 || true
                if [[ ! -s bc/libmath.h ]]; then
                    echo 'failed to generate bc libmath.h' >&2
                    exit 1
                fi
                if [[ $(head -c 2 bc/libmath.h) != '{"' ]]; then
                    awk '
                        { lines[NR] = $0 }
                        END {
                            n = NR - 1
                            if (n < 1) exit 1
                            for (i = 1; i < n; i++) {
                                if (i == 1) printf "{\"%s\",\n", lines[i]
                                else printf "\"%s\",\n", lines[i]
                            }
                            printf "\"%s\",0}\n", lines[n]
                        }
                    ' bc/libmath.h > bc/libmath.h.fixed
                    mv bc/libmath.h.fixed bc/libmath.h
                    touch bc/libmath.h
                fi
                make -C bc -j"$(nproc)" bc >/dev/null
            )
            bc_bin="$bc_src/bc/bc"
        fi
        [[ -x $bc_bin ]]
        export PATH="$(dirname "$bc_bin"):$PATH"

        echo "building Linux $linux_version arm64 Image with CONFIG_KEXEC_FILE=y"
        make -s -C "$linux_src" O="$linux_build" ARCH=arm64 CROSS_COMPILE=aarch64-linux-musl- \
            BC="$bc_bin" KCONFIG_ALLCONFIG="$linux_config" allnoconfig
        grep -qx 'CONFIG_KEXEC_FILE=y' "$linux_build/.config"
        make -s -C "$linux_src" O="$linux_build" ARCH=arm64 CROSS_COMPILE=aarch64-linux-musl- \
            BC="$bc_bin" -j"$(nproc)" Image
    fi
fi

[[ -s $linux_image ]]
if [[ -x "$repo_root/target/debug/tg-xtask" ]] \
    && "$repo_root/target/debug/tg-xtask" --help >/dev/null 2>&1; then
    export XTASK_BIN="$repo_root/target/debug/tg-xtask"
fi
bash "$case_dir/run.sh" "$linux_image"
