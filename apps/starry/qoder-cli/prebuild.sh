#!/usr/bin/env bash
set -euo pipefail

: "${STARRY_WORKSPACE:?Run via cargo xtask starry app qemu}"
: "${STARRY_OVERLAY_DIR:?Missing StarryOS overlay directory}"
if [[ "${STARRY_ARCH:-}" != x86_64 ]]; then
    echo "Qoder CLI requires an x86_64 guest" >&2
    exit 1
fi

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="$STARRY_WORKSPACE"
overlay_dir="$STARRY_OVERLAY_DIR"
host_os="$(uname -s)"
host_arch="$(uname -m)"

archive="$workspace/target/qoder-cli/assets/qodercli-linux-x64-musl.tar.gz"
if [[ ! -f "$archive" ]]; then
    printf 'Missing %s. See apps/starry/qoder-cli/README.md for asset setup.\n' "$archive" >&2
    exit 1
fi

sha256=fa4cd64f67d7a6f5c26033a0db8c8bfda226491badca21f6b9c4c34e6ab24c3b
printf '%s  %s\n' "$sha256" "$archive" | sha256sum -c -
bin="$overlay_dir/usr/local/bin/qodercli"
mkdir -p "$(dirname "$bin")"
tar -xOzf "$archive" ./qodercli > "$bin"
chmod 0755 "$bin"

install -Dm0755 "$app_dir/qoder-level1.sh" "$overlay_dir/usr/bin/qoder-level1.sh"
install -Dm0755 "$app_dir/qoder-level2.sh" "$overlay_dir/usr/bin/qoder-level2.sh"

build_runner() {
    echo "prebuild: building qoder-cli-runner (x86_64-unknown-linux-musl)..."
    (
        # Isolate the standalone guest runner from ambient host/kernel RUSTFLAGS
        # so host-arch flags cannot poison target-specific musl flags.
        unset CARGO_ENCODED_RUSTFLAGS RUSTFLAGS

        if [[ -z "${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-}" ]]; then
            local rustc_sysroot host_triple sysroot_lld
            rustc_sysroot="$(rustc --print sysroot)"
            host_triple="$(rustc -vV | awk '$1 == "host:" { print $2 }')"
            sysroot_lld="${rustc_sysroot}/lib/rustlib/${host_triple}/bin/rust-lld"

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
            --offline \
            --manifest-path "$app_dir/runner/Cargo.toml" \
            --target x86_64-unknown-linux-musl \
            --target-dir "$workspace/target/qoder-cli/runner-target"
    )
    local runner_bin="$workspace/target/qoder-cli/runner-target/x86_64-unknown-linux-musl/release/qoder-cli-runner"
    local phdrs
    phdrs="$(LC_ALL=C readelf -lW "$runner_bin")"
    if awk '$1 == "INTERP" { found = 1 } END { exit !found }' <<< "$phdrs"; then
        echo "error: qoder-cli-runner must be statically linked without PT_INTERP" >&2
        exit 1
    fi
    install -Dm0755 "$runner_bin" "$overlay_dir/usr/local/bin/qoder-cli-runner"
}

build_runner
echo "prebuild: qoder-cli L1+L2 overlay ready in $overlay_dir"
