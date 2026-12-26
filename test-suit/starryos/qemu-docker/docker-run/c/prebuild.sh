#!/bin/sh
# Downloads the prebuilt Docker static bundle for the docker-run case into the
# staging root. Runs inside the Alpine toolchain staging sysroot under
# qemu-user; `curl` resolves through the axbuild guest command wrappers (see
# scripts/axbuild/src/test/build/wrappers.rs).
#
# The hello-world image the case runs is a committed case asset
# (../assets/hello-world-load.tar, rebuilt by ../rebuild-image-asset.sh); it is
# installed by CMake and never fetched here.
set -eu

STAGING="${STARRY_STAGING_ROOT:?}"
DOCKER_VERSION="27.5.1"
# sha256 of the upstream static bundle docker-<ver>.tgz. Docker publishes no
# checksum file for the static bundles, so the digest of the release asset is
# pinned here.
DOCKER_SHA256="e6b53725a73763ab3f988c73f8772eaed429754c1a579db5ff11f21990fd1817"
DOCKER_URL="${STARRY_DOCKER_URL:-https://download.docker.com/linux/static/stable/aarch64/docker-${DOCKER_VERSION}.tgz}"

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

# The static bundle carries the whole engine: dockerd, the docker CLI, the
# containerd daemon and shim, runc, ctr, docker-proxy and docker-init. Every
# binary is statically linked, so nothing from the guest's libc is needed.
retry 3 curl -fsSL --retry 2 -o "$STAGING/docker.tgz" "$DOCKER_URL"
echo "$DOCKER_SHA256  $STAGING/docker.tgz" | sha256sum -c -
mkdir -p "$STAGING/opt/docker"
tar xzf "$STAGING/docker.tgz" -C "$STAGING/opt/docker" --strip-components=1
rm -f "$STAGING/docker.tgz"
for tool in dockerd docker containerd containerd-shim-runc-v2 runc \
    docker-proxy docker-init; do
    [ -x "$STAGING/opt/docker/$tool" ] || {
        echo "prebuild: $tool missing after extract" >&2
        exit 1
    }
done
