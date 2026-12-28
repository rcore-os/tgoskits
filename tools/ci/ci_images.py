#!/usr/bin/env python3
"""Resolve CI images against public GHCR."""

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
# Every image except base derives from base. The first path is its Dockerfile.
IMAGES = {
    "base": (None, ("tools/containers/Dockerfile", "rust-toolchain.toml",
                    "apps/starry/hdl-lang/setup-hdl-toolchain.sh", "tools/containers/install-go.sh",
                    "drivers/net/aic8800/firmware.sha256", "tools/containers/install-aic8800.sh",
                    "tools/containers/check-env.sh", "tools/containers/check-qemu.sh")),
    "axvisor-lvz": ("base", ("tools/containers/Dockerfile.axvisor-lvz",)),
    "formal-verification": ("base", ("tools/containers/formal-verification/Dockerfile",
                                      "tools/containers/formal-verification/check-env.sh")),
    **{name: ("base", ("tools/containers/starry/Dockerfile", "tools/containers/starry/prepare.sh",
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
    return registry_reference(repository(name), image_tag(name, parent))


def registry_reference(image, tag, *, timeout=30):
    path = image.removeprefix("ghcr.io/")
    try:
        with urlopen(f"https://ghcr.io/token?service=ghcr.io&scope=repository:{path}:pull", timeout=timeout) as r:
            token = json.load(r)["token"]
        request = Request(f"https://ghcr.io/v2/{path}/manifests/{tag}", method="HEAD", headers={
            "Authorization": f"Bearer {token}",
            "Accept": ", ".join(("application/vnd.oci.image.index.v1+json",
                                 "application/vnd.oci.image.manifest.v1+json",
                                 "application/vnd.docker.distribution.manifest.list.v2+json",
                                 "application/vnd.docker.distribution.manifest.v2+json")),
        })
        with urlopen(request, timeout=timeout) as r:
            digest = r.headers["Docker-Content-Digest"]
    except HTTPError as error:
        # An anonymous token for a package not yet created may also return 403.
        if error.code in (403, 404):
            return ""
        raise
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest or ""):
        raise ValueError(f"missing registry digest for {image}:{tag}")
    return f"{image}@{digest}"


def matrix_images(rows, changed_paths):
    # Build a directly edited image even if no check consumes it (e.g. Verus).
    changed = set(changed_paths)
    selected = {row["container_image"] for row in rows if row["container_image"]}
    selected.update(name for name, (_, files) in IMAGES.items()
                    if not changed.isdisjoint(files))
    return sorted(selected)


def resolve(target, lookup_image=lookup, *, requested=None, allow_temporary_base=False):
    choices = {"auto": IMAGES if requested is None else requested, "all": IMAGES,
               "both": {"base", "axvisor-lvz"}, "starry": STARRY,
               "nightly": {"base"} if requested is None else requested}
    selected = set(choices.get(target, {target}))
    if unknown := selected.difference(IMAGES):
        raise ValueError(f"unknown CI images: {sorted(unknown)}")
    refresh = selected if target not in ("auto", "nightly") else set()
    refs = {}
    if selected:
        refs["base"] = "" if "base" in refresh else lookup_image("base", "")
    # Every derived image is independent once the base digest is known.
    derived = [name for name in IMAGES if name in selected and name != "base"]
    with ThreadPoolExecutor(max_workers=len(IMAGES)) as pool:
        pending = {name: pool.submit(lookup_image, name, refs["base"])
                   for name in derived if refs["base"] and name not in refresh}
        for name in derived:
            refs[name] = pending[name].result() if name in pending else ""
    missing = [name for name, ref in refs.items() if not ref]
    if target == "nightly" and missing and not (allow_temporary_base and missing == ["base"]):
        raise RuntimeError(f"unpublished images for this revision: {', '.join(missing)}")
    return {"refs": refs, "missing": missing, "starry": [n for n in STARRY if n in missing],
            "derived": [n for n in missing if n != "base"],
            "additional": [n for n in missing if n not in ("base", "axvisor-lvz")]}


def build_config(name, env):
    if env.get("PUBLISH") == "true" and (
        env["GITHUB_REF"] not in ("refs/heads/main", "refs/heads/dev")
        or env["GITHUB_EVENT_NAME"] not in ("push", "workflow_dispatch")
    ):
        raise ValueError("untrusted image publication")
    parent = env.get("PARENT_REF", "")
    return {"image": repository(name), "prefix": f"{name}-" if name in STARRY else "",
            "tag": image_tag(name, parent), "dockerfile": IMAGES[name][1][0],
            "arch": name[7:] if name in STARRY else ""}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", choices=[*IMAGES, "auto", "both", "starry", "all", "nightly"],
                        default="auto")
    parser.add_argument("--build", choices=IMAGES)
    args = parser.parse_args()
    if args.build:
        outputs = build_config(args.build, os.environ)
    else:
        preview = (os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch"
                   and os.environ.get("GITHUB_REF") not in ("refs/heads/main", "refs/heads/dev"))
        plan = resolve(args.target, requested=json.loads(os.environ.get("MATRIX_IMAGES", "null")),
                       allow_temporary_base=preview)
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(summary, "a", encoding="utf-8") as output:
                print("### 容器镜像\n", file=output)
                for name, ref in plan["refs"].items():
                    action = f"复用 `{ref}`" if ref else "本次构建"
                    print(f"- `{name}` {action}", file=output)
                if not plan["refs"]:
                    print("本次检查无需容器镜像。", file=output)
        outputs = {"images": json.dumps(plan, separators=(",", ":"))}
    for key, value in outputs.items():
        print(f"{key}={value}")


if __name__ == "__main__":
    main()
