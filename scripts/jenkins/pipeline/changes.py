"""Select Jenkins checks using the repository's package graph and test discovery."""

from dataclasses import asdict, replace
from pathlib import Path
import os
import re
import subprocess
import sys
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "test"))
from ci_impact import ImpactError, analyze_pull_request, load_workspace_package_roots, test_suite_os
from ci_suite import (KTEST_SUITE_KINDS, SuiteRouteError, _ktest_selections,
                      check_matches_input, resolve_suite_selections)
from routing import guest_builds, route_checks


def match_reason(check, impact, inputs, *, path_only=False):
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
    # Application-only edits keep explicit dependencies such as qperf above.
    if path_only:
        return None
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
    # Inputs alone can identify a specific board or QEMU suite. With package
    # changes, targets also include independent axtest architectures.
    if (not impact.input_selections or impact.changed_packages) and targets.intersection(impact.targets):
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


def guest_lock_only(root, base, packages):
    """Ignore only dependency lists of standalone guests, never shared resolutions."""
    def snapshot(revision):
        data = subprocess.check_output(["git", "show", f"{revision}:Cargo.lock"],
                                       cwd=root, timeout=30, text=True)
        lock = tomllib.loads(data)
        if lock.get("version") not in (3, 4):
            raise ValueError("Unsupported Cargo.lock format")
        found = set()
        for entry in lock["package"]:
            deps = entry.get("dependencies", [])
            if not isinstance(deps, list) or not all(isinstance(dep, str) for dep in deps):
                raise ValueError("Invalid Cargo.lock dependencies")
            if entry["name"] in packages and "source" not in entry:
                found.add(entry["name"])
                entry.pop("dependencies", None)
            elif any(dep.partition(" ")[0] in packages for dep in deps):
                raise ValueError("Guest package has other consumers")
        if found != packages:
            raise ValueError("Missing guest in Cargo.lock")
        return lock

    return snapshot(base) == snapshot("HEAD")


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
    # The shared classifier ignores some app inputs before considering Cargo.lock.
    # Defer only that fallback until Jenkins has resolved the exact Guest owners.
    if impact.full and not (impact.ignored_apps and set(impact.changed_paths).difference(
            impact.ignored_apps, impact.ignored_markdown) == {"Cargo.lock"}):
        return full(checks, report, impact.reason)
    if any(p.startswith(("jenkins/", "scripts/jenkins/")) for p in impact.changed_paths):
        return full(checks, report, "Jenkins configuration changed")

    return select(root, checks, impact, base, report, roots=roots)


def select(root, checks, impact, since, report=None, *, roots=None):
    report = {} if report is None else report
    checks, broad, narrowable = route_checks(root, checks)
    app_paths = {Path(p) for p in impact.changed_paths
                 if p.startswith("apps/") and p not in impact.ignored_markdown}
    guests, covered, packages = set(), set(), set()
    if app_paths:
        try:
            if roots is None:
                roots = load_workspace_package_roots(root)
            for check in checks:
                for package, config in guest_builds(root, check):
                    directory = roots[package]
                    matches = {p for p in app_paths if p == config or p.is_relative_to(directory)}
                    if matches:
                        guests.add(check["id"])
                        packages.add(package)
                        covered.update(map(str, matches))
            if guests and "Cargo.lock" in impact.changed_paths:
                if not guest_lock_only(root, since, packages):
                    return full(checks, report, "Cargo.lock changes outside selected guests")
                covered.add("Cargo.lock")
                report["guest_lock_packages"] = sorted(packages)
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
            return full(checks, report, f"cannot resolve AxVisor guests: {error}")
    # Nightly suites do not provide daily coverage for a soft global input.
    nightly = {p for p in impact.test_suite_paths if p.startswith(("apps/", "benchmarks/"))}
    if nightly:
        report["nightly_paths"] = sorted(nightly)
        daily = set(impact.changed_paths).difference(nightly, impact.ignored_apps, impact.ignored_markdown)
        if daily == {"Cargo.lock"} and "Cargo.lock" not in covered:
            return full(checks, report, "Cargo.lock has no accompanying daily input")
    if impact.full:
        if "Cargo.lock" not in covered:
            return full(checks, report, impact.reason)
        impact = replace(impact, full=False, targets=(), affected_oses=(), reason="Guest-only lockfile change")
        report.update(asdict(impact))
    # Suppress coarse architecture matches only when every other input has
    # its own explicit path or suite route. Keep mixed package changes broad.
    remaining = set(impact.changed_paths).difference(
        covered, impact.ignored_apps, impact.ignored_markdown, impact.test_suite_paths)
    path_only = (not remaining and not impact.changed_packages
                 and any(p.startswith("apps/") for p in impact.changed_paths))
    inputs = {system + ":all" for system in broad
              if any(target.startswith(system + ":") for target in impact.targets)}
    for key in impact.input_selections:
        if key.partition(":")[0] in broad or not any(check_matches_input(c, key) for c in checks):
            key = key.partition(":")[0] + ":all"
        inputs.add(key)

    selected = {}
    for check in checks:
        reason = ("guest" if check["id"] in guests else
                  match_reason(check, impact, inputs, path_only=path_only))
        if reason:
            # A ktest registration owns the full command of its template.
            command = check["command"] if reason in ("ktest", "guest") else check.get("incremental_command", check["command"])
            selected[check["id"]] = dict(check, command=command, reason=reason)

    paths_by_system = {}
    for path in impact.test_suite_paths:
        system = test_suite_os(Path(path))
        if not system:
            return full(checks, report, f"unknown suite {path}")
        # The shared resolver also knows nightly suites. They have no daily
        # template, so resolving them here would expand the whole OS.
        if path in nightly:
            continue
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
        # Common inputs fan out to all suites before the resolver deduplicates
        # leaves. Network fixtures only affect boards, even in a mixed change.
        common = Path("test-suit/starryos/common")
        all_suites = system == "starry" and any(
            Path(path).is_relative_to(common) and not Path(path).is_relative_to(common / "network")
            for path in paths
        )
        shared = {case.template_id for case in cases
                  if system == "starry" and Path(case.source_path).match("starryos/qemu/standard/build-*.toml")}
        for case in cases:
            if case.template_id in selected:
                continue
            template = templates[case.template_id]
            # Preserve extra invocations and lab-specific flags once per check.
            if all_suites or case.template_id in shared or case.template_id not in narrowable:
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
