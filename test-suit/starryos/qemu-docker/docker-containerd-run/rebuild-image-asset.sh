#!/bin/sh
# Rebuilds c/assets/busybox-1.36.1-oci.tar: the offline OCI image archive the
# docker-containerd-run case imports with `ctr images import`.
#
# The guest cannot pull from a registry (the kernel has no netfilter, and the
# case must not depend on Docker Hub at test time), so the archive is a
# committed case asset. It is assembled on the build host from the Docker Hub
# registry v2 API: the linux/arm64 manifest of the official `busybox` image is
# fetched together with its config and layer blobs, and repacked as an OCI
# layout. Every blob keeps its registry digest, so the result is
# content-addressed and this script reproduces the same archive.
#
# Usage (from the repository root):
#   test-suit/starryos/qemu-docker/docker-containerd-run/rebuild-image-asset.sh
#
# Requires: curl, python3, tar. Network access to auth.docker.io and
# registry-1.docker.io is needed only for this rebuild, never for a test run.
set -eu

IMAGE_TAG="${BUSYBOX_TAG:-1.36.1}"
REGISTRY=https://registry-1.docker.io
REPO=library/busybox
# Resolve the output before changing directory: `tar` runs from $WORK.
OUT="$(cd "$(dirname "$0")" && pwd)/c/assets/busybox-${IMAGE_TAG}-oci.tar"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

fail() {
    echo "rebuild-image-asset: $*" >&2
    exit 1
}

# registry_get <path> <output>: one authenticated registry request.
registry_get() {
    curl -fsSL --retry 3 --retry-delay 2 \
        -H "Authorization: Bearer $TOKEN" \
        "$@" </dev/null
}

TOKEN="$(curl -fsSL \
    "https://auth.docker.io/token?service=registry.docker.io&scope=repository:${REPO}:pull" |
    sed 's/.*"token":"\([^"]*\)".*/\1/')"
[ -n "$TOKEN" ] || fail "could not obtain a registry pull token"

# 1. Resolve the linux/arm64 manifest from the tag's index.
registry_get \
    -H "Accept: application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.index.v1+json" \
    -o index.json "$REGISTRY/v2/${REPO}/manifests/${IMAGE_TAG}" ||
    fail "could not fetch the manifest index for ${REPO}:${IMAGE_TAG}"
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
python3 - <<'PY' >blobs.txt
import json

manifest = json.load(open("manifest.json"))
print(manifest["config"]["digest"])
for layer in manifest["layers"]:
    print(layer["digest"])
PY
mkdir -p blobs/sha256
while read -r DIGEST; do
    registry_get -o "blobs/${DIGEST}" "$REGISTRY/v2/${REPO}/blobs/${DIGEST}" ||
        fail "could not fetch blob ${DIGEST}"
done <blobs.txt

# 3. Verify every blob against its registry digest, then pack the OCI layout.
# The digest check is the integrity gate: a truncated or substituted blob
# aborts here instead of reaching `ctr images import`.
python3 - <<'PY'
import hashlib
import json

manifest = json.load(open("manifest.json"))
expected = [manifest["config"]["digest"]] + [l["digest"] for l in manifest["layers"]]
for digest in expected:
    data = open("blobs/" + digest, "rb").read()
    actual = "sha256:" + hashlib.sha256(data).hexdigest()
    if actual != digest:
        raise SystemExit(f"digest mismatch: expected {digest}, got {actual}")
manifest_bytes = open("manifest.json", "rb").read()
manifest_digest = "sha256:" + hashlib.sha256(manifest_bytes).hexdigest()
layout = {"imageLayoutVersion": "1.0.0"}
index = {
    "schemaVersion": 2,
    "mediaType": "application/vnd.oci.image.index.v1+json",
    "manifests": [
        {
            "mediaType": manifest["mediaType"],
            "digest": manifest_digest,
            "size": len(manifest_bytes),
            "platform": {"architecture": "arm64", "os": "linux"},
            "annotations": {"org.opencontainers.image.ref.name": "busybox:" + "1.36.1"},
        }
    ],
}
import os
import shutil

os.makedirs("oci/blobs/sha256", exist_ok=True)
# Blobs were downloaded under `blobs/<digest>`; the manifest lives apart.
for digest in expected:
    shutil.move("blobs/" + digest, "oci/blobs/sha256/" + digest.removeprefix("sha256:"))
open("oci/blobs/sha256/" + manifest_digest.removeprefix("sha256:"), "wb").write(manifest_bytes)
json.dump(layout, open("oci/oci-layout", "w"))
json.dump(index, open("oci/index.json", "w"))
print("verified", len(expected), "blobs; manifest", manifest_digest)
PY

tar cf "$OUT" -C oci oci-layout index.json blobs
echo "rebuild-image-asset: wrote $OUT ($(wc -c <"$OUT") bytes)"
