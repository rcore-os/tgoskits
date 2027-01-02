#!/usr/bin/env python3
"""Repository-side CI checks and local execution for tg-xtask."""

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import ci_plan
from ci_impact import ImpactError
from ci_suite import is_system_suite
from ci_system_routes import (
    ProductRecord,
    SystemRoute,
    SystemRouteError,
    validate_system_routes,
)

PROTOCOL_VERSION = 1


def main() -> int:
    args = _parse_args()
    try:
        manifests = _discover_manifests(ci_plan.CHECKS_ROOT)
        if args.action == "check":
            count = check_catalog(manifests, json.load(sys.stdin))
        else:
            count = run_local_checks(manifests, args)
        # Executable commands, environment values and runner data never cross
        # the boundary. Child stdout/stderr remain attached to the caller.
        args.result.write_text(
            json.dumps({"schema_version": PROTOCOL_VERSION, "count": count}),
            encoding="utf-8",
        )
        return 0
    except (ImpactError, OSError, ValueError) as error:
        print(f"CI {args.action}: {error}", file=sys.stderr)
        return 1


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="action", required=True)
    check = subparsers.add_parser("check")
    test = subparsers.add_parser("test")
    for action in (check, test):
        action.add_argument("--protocol", type=int, choices=[PROTOCOL_VERSION], required=True)
        action.add_argument("--result", type=Path, required=True)
    selectors = test.add_mutually_exclusive_group()
    selectors.add_argument("--group")
    selectors.add_argument("--manifest", action="append", default=[])
    test.add_argument("--include-board", action="store_true")
    return parser.parse_args()


def _discover_manifests(checks_dir: Path) -> list[Path]:
    sources = sorted(path for path in checks_dir.iterdir() if path.suffix == ".toml" and path.is_file())
    if not sources:
        raise ci_plan.PlanError(f"{checks_dir} must contain at least one TOML check manifest")
    return sources


def check_catalog(manifests: list[Path], request: Any) -> int:
    records = _read_records(request)
    missing_manifests = set(ci_plan.MAIN_PLAN_MANIFESTS) - set(manifests)
    if missing_manifests:
        raise ci_plan.PlanError(
            f"missing CI check manifest: {', '.join(path.name for path in sorted(missing_manifests))}"
        )
    checks = ci_plan.load_catalog(manifests)
    routes = []
    for check in checks:
        suites = [suite for suite in check.get("suite", ()) if is_system_suite(check, suite)]
        if not suites:
            continue
        _validate_workflow(check)
        routes.extend((SystemRoute.from_registration(suite), check) for suite in suites)
    return validate_system_routes(routes, records)


def _read_records(request: Any) -> list[ProductRecord]:
    if (
        not isinstance(request, dict)
        or type(request.get("schema_version")) is not int
        or request["schema_version"] != PROTOCOL_VERSION
        or not isinstance(request.get("records"), list)
    ):
        raise ci_plan.PlanError("invalid CI catalog request or unsupported protocol version")
    records = []
    route_fields = ("os", "env", "target", "tier", "resource")
    for index, item in enumerate(request["records"], start=1):
        if (
            not isinstance(item, dict)
            or any(
                not isinstance(item.get(field), str) or not item[field]
                for field in (*route_fields, "id", "variant")
            )
            or item["env"] not in {"qemu", "board"}
            or item["tier"] not in {"main", "nightly", "manual"}
            or not isinstance(item.get("requires"), list)
            or any(not isinstance(requirement, str) or not requirement for requirement in item["requires"])
        ):
            raise ci_plan.PlanError(f"invalid product catalog record {index}")
        route = SystemRoute(*(item[field] for field in route_fields))
        records.append(ProductRecord(route, item["id"], item["variant"], frozenset(item["requires"])))
    return records


def _validate_workflow(check: dict[str, Any]) -> None:
    source = ci_plan.WORKSPACE_ROOT / check["source"]
    phase = check["phase"]
    if phase == "test" and source in ci_plan.MAIN_MANIFESTS:
        if check["group"] not in ci_plan.TEST_GROUP_OUTPUT_PREFIXES:
            raise ci_plan.PlanError(f"check '{check['id']}' has no main workflow output group")
        events = ("push", "pull_request", "workflow_dispatch")
    elif phase == "nightly" and source == ci_plan.AXVISOR_NIGHTLY_MANIFEST:
        events = ("schedule", "workflow_dispatch")
    else:
        raise ci_plan.PlanError(
            f"check '{check['id']}' is not in an active workflow for its system tier"
        )

    # Test the workflow's upstream events without local secrets, selection,
    # git impact or fork eligibility changes.
    for event in events:
        context = ci_plan.PlanContext(
            repository=ci_plan.UPSTREAM_REPOSITORY,
            repository_owner=ci_plan.UPSTREAM_REPOSITORY.split("/", maxsplit=1)[0],
            head_repository=ci_plan.UPSTREAM_REPOSITORY,
            event_name=event,
            include_nightly=phase == "nightly",
        )
        if not ci_plan._is_enabled(check, context):
            raise ci_plan.PlanError(
                f"check '{check['id']}' is not eligible for the {phase} workflow's {event} event"
            )


def run_local_checks(manifests: list[Path], args: argparse.Namespace) -> int:
    checks = ci_plan.load_check_documents(manifests)
    selected, skipped = _select_checks(checks, args)
    if skipped:
        print(
            f"skipping {len(skipped)} physical-board CI check(s); pass --include-board to run them:",
            file=sys.stderr,
        )
        for check in skipped:
            print(f"  - {check['id']} (runner: {check['runner']})", file=sys.stderr)

    total = len(selected)
    print(f"running {total} CI check(s) from {ci_plan.CHECKS_ROOT}", flush=True)
    for index, check in enumerate(selected, start=1):
        print(f"[{index}/{total}] {check['group']} / {check['id']}: {check['name']}", flush=True)
        command = ci_plan._check_command(check, None).strip()
        try:
            subprocess.run(
                ["bash", "-e", "-o", "pipefail", "-c", command],
                cwd=ci_plan.WORKSPACE_ROOT,
                check=True,
            )
        except subprocess.CalledProcessError as error:
            # CalledProcessError would also display the executable script.
            raise ci_plan.PlanError(
                f"CI check '{check['id']}' failed (exit {error.returncode})"
            ) from None
    return total


def _select_checks(
    checks: list[dict[str, Any]], args: argparse.Namespace
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    manifest_names = {Path(check["source"]).stem for check in checks}
    manifests = _select_manifests(manifest_names, args.manifest)
    group = None
    if args.group is not None:
        if not args.group.strip():
            raise ci_plan.PlanError("--group must not be empty")
        group = _normalize_name(args.group)
        if not group:
            raise ci_plan.PlanError("--group must contain at least one alphanumeric character")
        if group == "all":
            group = None

    selected, skipped = [], []
    selectors = set()
    for check in checks:
        phase = check["phase"]
        stem = Path(check["source"]).stem
        groups = (stem, check["manifest_group"], check["group"])
        if phase != "nightly":
            selectors.update(("benchmarks",) if phase == "benchmark" else groups)
        if manifests is not None:
            matches = _normalize_name(stem) in manifests
        elif phase == "nightly":
            matches = False
        elif phase == "benchmark" or group == "benchmarks":
            matches = phase == "benchmark" and group == "benchmarks"
        else:
            matches = group is None or group in map(_normalize_name, groups)
        if matches:
            # Also skip label-based board checks that use a raw script rather
            # than a system route. Examples include benchmark checks.
            needs_board = "board" in check["runs_on"]
            (skipped if needs_board and not args.include_board else selected).append(check)

    if not selected:
        if skipped:
            raise ci_plan.PlanError(
                f"no runnable CI checks selected; {len(skipped)} physical-board check(s) "
                "were skipped (pass --include-board to run them)"
            )
        if args.group is not None:
            raise ci_plan.PlanError(
                f"no CI checks match group `{args.group}`; available selectors: "
                f"{', '.join(sorted(selectors))}"
            )
        raise ci_plan.PlanError("no CI checks selected")
    return selected, skipped


def _select_manifests(names: set[str], requested: list[str]) -> set[str] | None:
    if not requested:
        return None
    available = {_normalize_name(name) for name in names}
    selected = set()
    for raw in requested:
        if not raw.strip():
            raise ci_plan.PlanError("--manifest must not be empty")
        key = _normalize_name(Path(raw.strip()).name.removesuffix(".toml"))
        if not key:
            raise ci_plan.PlanError(f"manifest selector `{raw}` must contain a file name")
        if key not in available:
            raise ci_plan.PlanError(
                f"unknown CI check manifest `{raw}`; available manifests: {', '.join(sorted(names))}"
            )
        selected.add(key)
    return selected


def _normalize_name(value: str) -> str:
    return "".join(ch.lower() for ch in value if ch.isascii() and ch.isalnum())


if __name__ == "__main__":
    sys.exit(main())
