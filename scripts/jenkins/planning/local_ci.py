"""Run Jenkins catalog commands locally, without Docker or Jenkins credentials."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from cargo_command import configure_profiles
from matrix import CATALOGS, catalog

# Preserve the aggregate selectors accepted by cargo xtask ci test.
GROUPS = {"common": "static", "preflight": "static", "starryos": "starry",
          "starry-apps": "starry-apps", "axvisor-nightly": "axvisor-nightly",
          "benchmarks": "benchmarks"}


def select(group, manifests, include_board):
    group = "all" if group is None else group.strip().lower().replace(" ", "-")
    selectors = {Path(name).as_posix().lower().removesuffix(".toml") for name in manifests} or {group}
    selected = []
    matched = set()
    skipped = []
    for mode in CATALOGS:
        for check in catalog(mode, with_source=True):
            source = check["manifest"]
            phase = check["phase"] if mode == "main" else mode
            keys = {phase, source}
            keys.update(alias for alias, target in GROUPS.items() if target == phase)
            if mode == "main":
                keys.add("all")
                if source == "workspace/boot" or check["id"].startswith("axloader-"):
                    keys.add("boot")
            if not selectors & keys:
                continue
            matched.update(selectors & keys)
            if check.get("board") and not include_board:
                skipped.append(check["id"])
            elif check["phase"] != "starry_build":
                selected.append(check)
    if selectors - matched:
        raise ValueError(f"Unknown Jenkins checks: {sorted(selectors - matched)}")
    if skipped:
        print("Skipping physical boards (use --include-board):", ", ".join(skipped), file=sys.stderr)
    if not selected:
        raise ValueError("No runnable checks selected")
    return selected


def hosted_checks():
    for check in catalog("main", with_source=True):
        if (not check.get("board")
                and not check.get("wifi_secrets") and not check.get("requires_kvm")):
            yield check


def hosted_matrix():
    plan = {"hosted": [], "portable": []}
    for check in hosted_checks():
        phase = "hosted" if check["phase"] == "static" else "portable"
        image = check.get("image", "standard")
        if phase == "hosted" and check["id"] in ("jenkins-tests", "ci-config"):
            image = "host"
        plan[phase].append(dict(id=check["id"], image=image, minutes=check["timeout_minutes"]))
    if not all(plan.values()):
        raise ValueError("External CI requires both Preflight and portable checks")
    return plan


def hosted_base(since):
    """Use the same comparison range and conservative fallback as the PR plan."""
    if not re.fullmatch("[0-9a-f]{40}", since):
        return ""
    from changes import analyze_pull_request, comparison_base

    root = Path.cwd()
    base = comparison_base(root, since, {}, event="pull_request", topic=False)
    if not base:
        return ""
    impact = analyze_pull_request(root, base)
    if impact.full or any(path.startswith("scripts/jenkins/") for path in impact.changed_paths):
        return ""
    return base


def run(checks, list_only, *, hosted=False):
    if not list_only and any(c.get("board") for c in checks) and not os.getenv("OSTOOL_SERVER"):
        raise ValueError("Set OSTOOL_SERVER for physical board checks")
    for check in checks:
        print(f"{check['manifest']} / {check['id']}: {check['name']}", flush=True)
        if list_only:
            continue
        env = dict(os.environ)
        configure_profiles(check, env)
        env.setdefault("SINCE_REF", "")
        for field, key in (("apk_region", "STARRY_APK_REGION"), ("apk_mirror", "STARRY_APK_MIRROR"),
                           ("cargo_jobs", "CARGO_BUILD_JOBS")):
            if check.get(field):
                env[key] = str(check[field])
        command = check["command"]
        if hosted and check.get("incremental_command"):
            env["SINCE_REF"] = hosted_base(env["SINCE_REF"])
            if env["SINCE_REF"]:
                command = check["incremental_command"]
        # Jenkins stashes the binary for other agents. Local runs share one workspace.
        command = command.replace("target/jenkins/prepared/tg-xtask ", "cargo xtask ")
        status = subprocess.run(["bash", "-eo", "pipefail", "-c", command], env=env).returncode
        if status:
            raise RuntimeError(f"CI check {check['id']} failed (exit {status})")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--group")
    scope.add_argument("--manifest", action="append", default=[])
    scope.add_argument("--hosted-matrix", action="store_true")
    scope.add_argument("--hosted-check")
    parser.add_argument("--include-board", action="store_true")
    parser.add_argument("--list", action="store_true")
    args = parser.parse_args()
    try:
        if args.hosted_matrix:
            print(json.dumps(hosted_matrix()))
        elif args.hosted_check:
            check, = [c for c in hosted_checks() if c["id"] == args.hosted_check]
            run([check], args.list, hosted=True)
        else:
            run(select(args.group, args.manifest, args.include_board), args.list)
    except (OSError, ValueError, RuntimeError) as exc:
        sys.exit(str(exc))
