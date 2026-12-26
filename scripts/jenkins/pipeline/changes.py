"""Select Jenkins checks using the repository's package graph and test discovery."""

from dataclasses import asdict
from pathlib import Path
import os
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "test"))
from ci_impact import ImpactError, analyze_pull_request, load_workspace_package_roots, test_suite_os
from ci_suite import (KTEST_SUITE_KINDS, SuiteRouteError, _ktest_selections,
                      check_matches_input, resolve_suite_selections)
from routing import route_checks


def match_reason(check, impact, inputs):
    # Registered ktests may live in standalone packages outside the OS suite roots.
    registrations = [(check, entry) for entry in check.get("suite", ()) if entry["kind"] in KTEST_SUITE_KINDS]
    if registrations and (
        any(entry["package"] in impact.affected_packages for _, entry in registrations)
        or any(_ktest_selections(registrations, Path(path)) for path in impact.changed_paths)
    ):
        return "ktest"
    # Explicit path checks also cover files inside a registered test suite.
    paths = check.get("impact_paths", ())
    if any(Path(path).is_relative_to(prefix) for prefix in paths for path in impact.changed_paths):
        return "path"
    if impact.exclusive and impact.test_suite_paths:
        return None
    targets = set(check.get("impact_targets", ()))
    packages = set(check.get("impact_packages", ()))
    if not (targets or packages or paths):
        return "always"
    if packages.intersection(impact.affected_packages):
        return "package"
    systems = {target.partition(":")[0] for target in targets}
    if systems.intersection(impact.affected_oses):
        return "system"
    if not impact.input_selections and targets.intersection(impact.targets):
        return "target"
    if any(check_matches_input(check, key) or
           (key.endswith(":all") and key.partition(":")[0] in systems) for key in inputs):
        return "input"
    return None


def full(checks, report, reason):
    report.update(strategy="full", fallback=str(reason))
    print(f"Using full Jenkins plan: {reason}", file=sys.stderr)
    return checks, ""


def comparison_base(root, since, report, *, event):
    """Resolve the package comparison range independently of check selection."""
    if event in ("workflow_dispatch", "schedule") and since in ("", "0" * 40):
        since = "HEAD^"
    verified = os.getenv("CLIPPY_TREE_BASE", "")
    clippy_only = event == "push" and not since and re.fullmatch("[0-9a-f]{40}", verified)
    if clippy_only:
        since = verified
    if not since:
        # The bridge deliberately omits the push base when it cannot verify PRs.
        report["fallback"] = "missing comparison base"
        return ""
    try:
        # A three-dot diff drops paths removed by a non-fast-forward push.
        # PRs compare against the fork point even when the target has advanced.
        result = subprocess.run(
            ["git", "merge-base", "--all", since, "HEAD"], cwd=root,
            capture_output=True, text=True, timeout=30,
        )
        bases = result.stdout.splitlines()
        if result.returncode or len(bases) != 1:
            raise ImpactError("missing or ambiguous merge base")
        base = bases[0]
        report["merge_base"] = base
        if clippy_only:
            report.update(clippy_tree_base=since, fallback="Clippy-only comparison base")
            return ""
        if event == "push" and base != since:
            if since == verified:
                report["clippy_tree_base"] = since
            raise ImpactError("non-fast-forward push")
        return base
    except (ImpactError, OSError, subprocess.TimeoutExpired) as error:
        report["fallback"] = str(error)
        print(f"Using full comparison range: {error}", file=sys.stderr)
        return ""


def incremental(root, checks, base, report):
    try:
        # The selected commit's history includes this base on every host.
        roots = load_workspace_package_roots(root)
        packages = {pkg for c in checks for pkg in c.get("impact_packages", [])}
        if packages - roots.keys():
            return full(checks, report, "incomplete workspace metadata")
        impact = analyze_pull_request(root, base, ci_package_roots=tuple(roots[p] for p in packages))
    except (ImpactError, OSError, subprocess.TimeoutExpired) as error:
        return full(checks, report, error)
    report.update(asdict(impact), strategy="incremental")
    if impact.full:
        return full(checks, report, impact.reason)
    if any(p.startswith(("jenkins/", "scripts/jenkins/")) for p in impact.changed_paths):
        return full(checks, report, "Jenkins configuration changed")

    return select(root, checks, impact, base, report)


def select(root, checks, impact, since, report=None):
    report = {} if report is None else report
    checks, broad, narrowable = route_checks(root, checks)
    inputs = {system + ":all" for system in broad
              if any(target.startswith(system + ":") for target in impact.targets)}
    for key in impact.input_selections:
        if key.partition(":")[0] in broad or not any(check_matches_input(c, key) for c in checks):
            key = key.partition(":")[0] + ":all"
        inputs.add(key)

    selected = {}
    for check in checks:
        reason = match_reason(check, impact, inputs)
        if reason:
            # A ktest registration owns the full command of its template.
            command = check["command"] if reason == "ktest" else check.get("incremental_command", check["command"])
            selected[check["id"]] = dict(check, command=command, reason=reason)

    paths_by_system = {}
    for path in impact.test_suite_paths:
        system = test_suite_os(Path(path))
        if not system:
            return full(checks, report, f"unknown suite {path}")
        if system not in impact.affected_oses:
            paths_by_system.setdefault(system, []).append(path)

    templates = {c["id"]: c for c in checks}
    for system, paths in paths_by_system.items():
        try:
            cases = [] if system in broad else resolve_suite_selections(root, checks, paths)
        except SuiteRouteError as error:
            print(error, file=sys.stderr)
            cases = []
        if not cases:
            print(f"Running all {system} checks for {paths}", file=sys.stderr)
            report.setdefault("expanded_systems", []).append(system)
            matches = [c for c in checks if c["phase"] == system or any(
                t.startswith(system + ":") for t in c.get("impact_targets", ()))]
            if not matches:
                return full(checks, report, f"no checks for {system}")
            selected.update((c["id"], dict(c, reason="system-fallback")) for c in matches)
            continue
        for case in cases:
            if case.template_id in selected:
                continue
            template = templates[case.template_id]
            # Preserve extra invocations and lab-specific flags once per check.
            if case.template_id not in narrowable:
                selected[case.template_id] = dict(template, reason="suite")
                continue
            selected[case.row_id] = dict(template, id=case.row_id, name=case.leaf_name,
                                         command=case.command, template_id=case.template_id, reason="suite")
    # A narrowed suite still owns its companion. Run it once across all leaves.
    for item in list(selected.values()):
        companion = item.get("also_run")
        if companion:
            selected.setdefault(companion, dict(templates[companion], reason="companion"))
    if not selected:
        return full(checks, report, "no check matched this change")
    return list(selected.values()), since
