#!/usr/bin/env python3
"""Check the release dependency graph and derive a dry-run config for Release-plz."""

import argparse
from collections import deque
import json
from pathlib import Path
import subprocess
import tomllib


CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"


def check_sources(metadata):
    """Follow normal and build edges from publishable members, across all targets."""
    root = Path(metadata["workspace_root"]).resolve()
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    pending = deque()
    for member in metadata["workspace_members"]:
        package = packages[member]
        if package["publish"] == []:
            continue
        if package["publish"] not in (None, ["crates-io"]):
            raise ValueError(f"{package['name']}: unsupported publish target {package['publish']}")
        pending.append((member, package["name"]))

    count = len(pending)
    if not count:
        raise ValueError("no publishable workspace packages")
    visited = set()
    while pending:
        key, chain = pending.popleft()
        if key in visited:
            continue
        visited.add(key)
        package = packages[key]
        # Resolved sources expose active patches, including transitive overrides.
        source = package["source"]
        if source is not None:
            if source != CRATES_IO:
                raise ValueError(f"{chain}: expected crates.io, resolved {source}")
        else:
            if not Path(package["manifest_path"]).resolve().is_relative_to(root):
                raise ValueError(f"{chain}: path outside the workspace")
            # Cargo strips git/path during packaging. Check the original declarations
            # as well, including renamed, optional and target-specific dependencies.
            for dep in package["dependencies"]:
                if dep["kind"] == "dev":
                    continue
                if dep["source"] not in (None, CRATES_IO):
                    raise ValueError(f"{chain} -> {dep['name']}: expected crates.io, got {dep['source']}")
                if dep.get("path") and dep["req"] == "*":
                    raise ValueError(f"{chain} -> {dep['name']}: path requires a version")

        for edge in nodes[key]["deps"]:
            if any(kind["kind"] != "dev" for kind in edge["dep_kinds"]):
                target = edge["pkg"]
                pending.append((target, f"{chain} -> {packages[target]['name']}"))
    print(f"Checked {count} publishable workspace packages, {len(visited)} packages reachable")


def plan_config(config):
    """Keep production release settings, delegating batch packaging to Cargo."""
    settings = tomllib.loads(config)
    if not settings["workspace"].get("release_always"):
        raise ValueError("the main merge is not the version PR, set release_always = true")
    plan = config.replace("[workspace]", "[workspace]\npublish = false", 1)
    settings["workspace"]["publish"] = False
    if tomllib.loads(plan) != settings:
        raise ValueError("could not disable per-package publishing for the release plan")
    return plan


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("plan", type=Path, help="temporary output outside the checkout")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked", "--all-features",
    ]))
    check_sources(metadata)
    args.plan.write_text(plan_config(Path("release-plz.toml").read_text()))


if __name__ == "__main__":
    try:
        main()
    except ValueError as error:
        raise SystemExit(f"Release preflight failed: {error}") from error
