#!/usr/bin/env python3
"""Resolve the CI image graph against immutable input tags on public GHCR."""

import argparse
import hashlib
import json
import os
import re
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]
ARCHES = ("aarch64", "loongarch64", "riscv64", "x86_64")
STARRY = tuple(f"starry-{arch}" for arch in ARCHES)
# Entries are topologically ordered. The first path is always the Dockerfile.
IMAGES = {
    "base": (None, ("tools/containers/Dockerfile", "rust-toolchain.toml",
                    "apps/starry/hdl-lang/setup-hdl-toolchain.sh", "tools/containers/install-go.sh",
                    "drivers/net/aic8800/firmware.sha256", "tools/containers/install-aic8800.sh",
                    "tools/containers/check-env.sh", "tools/containers/check-qemu.sh")),
    "axvisor-lvz": ("base", ("tools/containers/Dockerfile.axvisor-lvz",)),
    "formal-verification": ("base", ("tools/containers/formal-verification/Dockerfile",
                                      "tools/containers/formal-verification/check-env.sh")),
    "starry-deps": ("base", ("tools/containers/starry/Dockerfile.deps",
                             "tools/containers/starry/Dockerfile.deps.dockerignore", "Cargo.lock")),
    **{name: ("starry-deps", ("tools/containers/starry/Dockerfile", "tools/containers/starry/prepare.sh",
                              "tools/containers/starry/packages.sh", f"tools/containers/starry/{arch}.toml"))
       for name, arch in zip(STARRY, ARCHES)},
}


def image_tag(name, parent, root=ROOT):
    expected, files = IMAGES[name]
    if bool(expected) != bool(parent):
        raise ValueError(f"missing or unexpected parent for {name}")
    digest = hashlib.sha256(f"{name}\0{parent}\0".encode())
    for filename in files:
        digest.update(filename.encode() + b"\0")
        digest.update(hashlib.sha256((root / filename).read_bytes()).digest())
    return "inputs-" + digest.hexdigest()


def repository(name):
    repo = os.environ.get("GITHUB_REPOSITORY", "rcore-os/tgoskits").lower()
    # Existing public packages already allow anonymous pulls from fork checks.
    suffix = "-" + name if name in ("axvisor-lvz", "formal-verification") else ""
    return f"ghcr.io/{repo}-container{suffix}"


def lookup(name, parent):
    image = repository(name)
    path = image.removeprefix("ghcr.io/")
    tag = image_tag(name, parent)
    try:
        with urlopen(f"https://ghcr.io/token?service=ghcr.io&scope=repository:{path}:pull", timeout=30) as r:
            token = json.load(r)["token"]
        request = Request(f"https://ghcr.io/v2/{path}/manifests/{tag}", method="HEAD", headers={
            "Authorization": f"Bearer {token}",
            "Accept": ", ".join(("application/vnd.oci.image.index.v1+json",
                                 "application/vnd.oci.image.manifest.v1+json",
                                 "application/vnd.docker.distribution.manifest.list.v2+json",
                                 "application/vnd.docker.distribution.manifest.v2+json")),
        })
        with urlopen(request, timeout=30) as r:
            digest = r.headers["Docker-Content-Digest"]
    except HTTPError as error:
        # An anonymous token for a package not yet created may also return 403.
        if error.code in (403, 404):
            return ""
        raise
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest or ""):
        raise ValueError(f"missing registry digest for {image}:{tag}")
    return f"{image}@{digest}"


def resolve(target, lookup_image=lookup, *, allow_temporary_base=False):
    choices = {"auto": set(IMAGES), "all": set(IMAGES), "both": {"base", "axvisor-lvz"},
               "starry": set(STARRY), "nightly": {"base"}}
    selected = choices.get(target, {target})
    refresh = selected if target not in ("auto", "nightly") else set()
    required = set(selected)
    for name, (parent, _) in reversed(IMAGES.items()):
        if name in required and parent:
            required.add(parent)
    refs = {}
    # Sibling images have independent manifests. Query one level at a time.
    with ThreadPoolExecutor(max_workers=len(ARCHES)) as pool:
        while required:
            pending = {}
            for name, (parent, _) in IMAGES.items():
                if name not in required or (parent and parent not in refs):
                    continue
                if name in refresh or (parent and not refs[parent]):
                    refs[name] = ""
                else:
                    pending[name] = pool.submit(lookup_image, name, refs.get(parent, ""))
            refs.update((name, query.result()) for name, query in pending.items())
            required.difference_update(refs)
    if target == "nightly" and not refs["base"] and not allow_temporary_base:
        raise RuntimeError("base image for this revision has not been published")
    missing = [name for name, ref in refs.items() if not ref]
    return {"refs": refs, "missing": missing, "starry": [n for n in STARRY if n in missing]}


def jobs(env):
    group = env.get("GROUP")
    manual = not group
    if manual and env["GITHUB_EVENT_NAME"] != "workflow_dispatch":
        raise ValueError("manual image selection requires a dispatch")
    publish = manual or env["PUBLISH"] == "true"
    if publish and (env["GITHUB_REF"] not in ("refs/heads/main", "refs/heads/dev")
                    or env["GITHUB_EVENT_NAME"] not in ("push", "workflow_dispatch")):
        raise ValueError("untrusted image publication")
    plan = resolve(env["TARGET"]) if manual else json.loads(env["IMAGES"])
    missing = plan["missing"]
    if group == "starry":
        missing = [n for n in missing if n.startswith("starry-")]
    elif group:
        missing = [n for n in missing if n == group]
    leaves = [{"name": n, "parent": IMAGES[n][0]} for n in missing
              if n not in ("base", "starry-deps")]
    return {"refs": json.dumps(plan["refs"]), "base": json.dumps("base" in missing),
            "deps": json.dumps("starry-deps" in missing), "leaves": json.dumps(leaves),
            "publish": json.dumps(publish)}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", choices=[*IMAGES, "auto", "both", "starry", "all", "nightly"],
                        default="auto")
    parser.add_argument("--build", choices=IMAGES)
    parser.add_argument("--jobs", action="store_true")
    args = parser.parse_args()
    if args.jobs:
        outputs = jobs(os.environ)
    elif args.build:
        name = args.build
        parent = os.environ.get("PARENT_REF", "")
        prefix = f"{name}-" if name.startswith("starry-") else ""
        outputs = {"image": repository(name), "prefix": prefix, "tag": image_tag(name, parent),
                   "dockerfile": IMAGES[name][1][0], "arch": name[7:] if name in STARRY else ""}
    else:
        preview = (os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch"
                   and os.environ.get("GITHUB_REF") not in ("refs/heads/main", "refs/heads/dev"))
        plan = resolve(args.target, allow_temporary_base=preview)
        outputs = {"images": json.dumps(plan, separators=(",", ":"))}
    for key, value in outputs.items():
        print(f"{key}={value}")


if __name__ == "__main__":
    main()
