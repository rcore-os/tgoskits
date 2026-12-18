#!/bin/sh
# Downloads the prebuilt containerd and runc binaries for the
# docker-containerd-run case into the staging root. Runs inside the Alpine
# toolchain staging sysroot under qemu-user; `curl` resolves through the axbuild
# guest command wrappers (see scripts/axbuild/src/test/build/wrappers.rs).
#
# The busybox OCI image the case runs is a committed case asset
# (../assets/busybox-1.36.1-oci.tar, rebuilt by ../rebuild-image-asset.sh); it
# is installed by CMake and never fetched here.
set -eu

STAGING="${STARRY_STAGING_ROOT:?}"
CONTAINERD_VERSION="1.7.24"
# sha256 of the upstream release asset containerd-<ver>-linux-arm64.tar.gz.
CONTAINERD_SHA256="420406d2b34ebb422ab3755fbeede59bf3bfcfccf5cfa584b558c93769d99064"
CONTAINERD_URL="${STARRY_CONTAINERD_URL:-https://github.com/containerd/containerd/releases/download/v${CONTAINERD_VERSION}/containerd-${CONTAINERD_VERSION}-linux-arm64.tar.gz}"
RUNC_VERSION="1.1.15"
# sha256 of the upstream release asset, from the signed runc.sha256sum.
RUNC_SHA256="c680f8c470ffb228944ca80e1a4dbb6768b3ad97057350852e128847f9dd10bc"
RUNC_URL="${STARRY_RUNC_URL:-https://github.com/opencontainers/runc/releases/download/v${RUNC_VERSION}/runc.arm64}"

# retry <attempts> <command...>
retry() {
    attempts="$1"
    shift
    n=1
    while ! "$@"; do
        if [ "$n" -ge "$attempts" ]; then
            echo "prebuild: `$1` failed after $n attempts" >&2
            return 1
        fi
        sleep $((n * 5))
        n=$((n + 1))
    done
}

retry 3 apk add curl

# containerd ships containerd, ctr and the runc shim in one release tarball.
# `containerd` and `ctr` link glibc dynamically, which the Debian case rootfs
# provides; `containerd-shim-runc-v2` is static.
retry 3 curl -fsSL --retry 2 -o "$STAGING/containerd.tar.gz" "$CONTAINERD_URL"
echo "$CONTAINERD_SHA256  $STAGING/containerd.tar.gz" | sha256sum -c -
mkdir -p "$STAGING/opt/containerd"
tar xzf "$STAGING/containerd.tar.gz" -C "$STAGING/opt/containerd"
rm -f "$STAGING/containerd.tar.gz"
for tool in containerd ctr containerd-shim-runc-v2; do
    [ -x "$STAGING/opt/containerd/bin/$tool" ] || {
        echo "prebuild: $tool missing after extract" >&2
        exit 1
    }
done

# runc is a static Go binary from the signed upstream release (same artifact
# as the docker-runc-run case).
retry 3 curl -fsSL --retry 2 -o "$STAGING/opt/containerd/bin/runc" "$RUNC_URL"
chmod 0755 "$STAGING/opt/containerd/bin/runc"
echo "$RUNC_SHA256  $STAGING/opt/containerd/bin/runc" | sha256sum -c -
