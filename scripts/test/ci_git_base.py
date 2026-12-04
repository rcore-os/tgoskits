#!/usr/bin/env python3
"""Prepare a bounded immutable CI base and return its verified merge base."""

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path


def git(workspace: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args], cwd=workspace, capture_output=True, text=True
    )


def resolve_commit(workspace: Path, ref: str) -> str | None:
    result = git(workspace, "rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}")
    return result.stdout.strip() if result.returncode == 0 else None


def prepare_base(workspace: Path, ref: str, depth: int | None) -> str | None:
    if not ref:
        print("the incremental base is empty; using full verification", file=sys.stderr)
        return None
    fixed_ref = ref.lower() if re.fullmatch(r"[0-9a-fA-F]{40}", ref) else None
    commit = resolve_commit(workspace, fixed_ref or ref)
    if commit is None and fixed_ref:
        if depth is None or depth <= 0:
            print(
                "the incremental base is unavailable: no positive bounded fetch "
                "depth is configured; using full verification",
                file=sys.stderr,
            )
            return None
        fetched = git(
            workspace, "fetch", "--no-tags", "--no-recurse-submodules",
            f"--depth={depth}", "origin", fixed_ref,
        )
        if fetched.returncode != 0:
            print(
                f"fixed base fetch failed, exit {fetched.returncode}; "
                "using full verification",
                file=sys.stderr,
            )
            return None
        commit = resolve_commit(workspace, fixed_ref)
    if commit is None:
        print("the incremental base is unavailable; using full verification", file=sys.stderr)
        return None
    result = git(workspace, "merge-base", commit, "HEAD")
    if result.returncode != 0 or not result.stdout.strip():
        print(
            "the incremental base is unavailable: no common ancestor with HEAD "
            "can be verified; using full verification",
            file=sys.stderr,
        )
        return None
    return result.stdout.strip()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True)
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    parser.add_argument(
        "--depth", type=int,
        default=os.environ.get("CI_INCREMENTAL_FETCH_DEPTH"),
    )
    args = parser.parse_args()
    try:
        merge_base = prepare_base(args.workspace, args.base, args.depth)
    except OSError as error:
        print(
            f"the incremental base is unavailable: {error}; using full verification",
            file=sys.stderr,
        )
        return
    if merge_base:
        print(merge_base)


if __name__ == "__main__":
    main()
