#!/bin/sh
# Rebuilds c/assets/hello-world-load.tar: the offline image archive the
# docker-run case loads with `docker load`.
#
# The guest cannot pull from a registry (the kernel has no netfilter, and the
# case must not depend on Docker Hub at test time), so the archive is a
# committed case asset. It is assembled on the build host from the Docker Hub
# registry v2 API: the linux/arm64 manifest of the official `hello-world`
# image is fetched together with its config and layer, checked against the
# digests the registry states, and repacked in the layout `docker load`
# expects. Every blob keeps its registry digest, so this script reproduces
# the same image.
#
# Usage (from the repository root):
#   test-suit/starryos/qemu-docker/docker-run/rebuild-image-asset.sh
#
# Requires: curl, python3, tar. Network access to auth.docker.io and
# registry-1.docker.io is needed only for this rebuild, never for a test run.
set -eu

REPO=library/hello-world
TAG="${HELLO_WORLD_TAG:-latest}"
REGISTRY=https://registry-1.docker.io
# Resolve the output before changing directory: `tar` runs from $WORK.
OUT="$(cd "$(dirname "$0")" && pwd)/c/assets/hello-world-load.tar"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

fail() {
    echo "rebuild-image-asset: $*" >&2
    exit 1
}

# registry_get <url> <output>: one authenticated registry request. stdin is
# closed so curl never consumes the enclosing script's input.
registry_get() {
    curl -fsSL --retry 3 --retry-delay 2 \
        -H "Authorization: Bearer $TOKEN" "$@" </dev/null
}

TOKEN="$(curl -fsSL \
    "https://auth.docker.io/token?service=registry.docker.io&scope=repository:${REPO}:pull" </dev/null |
    sed 's/.*"token":"\([^"]*\)".*/\1/')"
[ -n "$TOKEN" ] || fail "could not obtain a registry pull token"

# 1. Resolve the linux/arm64 manifest from the tag's index.
registry_get \
    -H "Accept: application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.index.v1+json" \
    -o index.json "$REGISTRY/v2/${REPO}/manifests/${TAG}" ||
    fail "could not fetch the manifest index for ${REPO}:${TAG}"
MANIFEST_DIGEST="$(python3 - <<'PY'
import json

index = json.load(open("index.json"))
for manifest in index.get("manifests", []):
    platform = manifest.get("platform", {})
    if platform.get("os") == "linux" and platform.get("architecture") == "arm64":
        print(manifest["digest"])
        break
PY
)"
[ -n "$MANIFEST_DIGEST" ] || fail "no linux/arm64 manifest in the index"

# 2. Fetch that manifest, then its config and layer blobs by digest.
registry_get \
    -H "Accept: application/vnd.docker.distribution.manifest.v2+json, application/vnd.oci.image.manifest.v1+json" \
    -o manifest.json "$REGISTRY/v2/${REPO}/manifests/${MANIFEST_DIGEST}" ||
    fail "could not fetch the arm64 manifest"
CONFIG_DIGEST="$(python3 -c "import json; print(json.load(open('manifest.json'))['config']['digest'])")"
LAYER_DIGEST="$(python3 -c "import json; print(json.load(open('manifest.json'))['layers'][0]['digest'])")"
registry_get -o config.blob "$REGISTRY/v2/${REPO}/blobs/${CONFIG_DIGEST}" ||
    fail "could not fetch the config blob"
registry_get -o layer.blob "$REGISTRY/v2/${REPO}/blobs/${LAYER_DIGEST}" ||
    fail "could not fetch the layer blob"

# 3. Verify both blobs against the digests the registry states, then pack the
# `docker load` layout. The digest check is the integrity gate: a truncated or
# substituted blob aborts here instead of reaching `docker load`.
mkdir -p load
python3 - "$CONFIG_DIGEST" "$LAYER_DIGEST" <<'PY'
import hashlib
import json
import shutil
import sys

config_digest, layer_digest = sys.argv[1], sys.argv[2]
blobs = {"config.blob": config_digest, "layer.blob": layer_digest}
for name, expected in blobs.items():
    actual = "sha256:" + hashlib.sha256(open(name, "rb").read()).hexdigest()
    if actual != expected:
        raise SystemExit(f"digest mismatch for {name}: expected {expected}, got {actual}")

config_name = config_digest.removeprefix("sha256:") + ".json"
shutil.move("config.blob", "load/" + config_name)
shutil.move("layer.blob", "load/layer.tar")
json.dump(
    [{"Config": config_name, "RepoTags": ["hello-world:latest"], "Layers": ["layer.tar"]}],
    open("load/manifest.json", "w"),
)
print("verified config", config_digest)
print("verified layer ", layer_digest)
PY

tar cf "$OUT" -C load .
echo "rebuild-image-asset: wrote $OUT ($(wc -c <"$OUT") bytes)"
