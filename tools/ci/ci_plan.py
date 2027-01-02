#!/usr/bin/env python3

import argparse
import json
import os
import re
import shlex
import sys
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

if sys.version_info < (3, 11):
    raise SystemExit("ci_plan.py requires Python 3.11 or newer")

import tomllib
from ci_images import IMAGES, matrix_images
from ci_impact import (
    ARCH_TARGETS,
    CiImpact,
    ImpactError,
    SystemSince,
    analyze_pull_request,
    load_workspace_package_roots,
    render_summary,
    test_suite_os,
)
from ci_runner_profiles import (
    GLOBAL_DEFAULT_RUNNER,
    RunnerProfileError,
    is_board_runner,
    load_runner_profiles,
)
from ci_suite import (
    KTEST_SUITE_FIELDS,
    KTEST_SUITE_KINDS,
    SUITE_FIELDS,
    SUPPORTED_SUITE_KINDS,
    SYSTEM_SUITE_FIELDS,
    SuiteRouteError,
    SuiteSelection,
    check_matches_input,
    is_system_suite,
    resolve_suite_selections,
    validate_suite_catalog,
)
from ci_suite_paths import SYSTEM_SUITE_ROOTS, system_suite_os
from ci_system_routes import SystemRoute

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
UPSTREAM_REPOSITORY = "rcore-os/tgoskits"
CHECKS_ROOT = WORKSPACE_ROOT / ".github" / "ci" / "checks"
MAIN_MANIFESTS = (
    CHECKS_ROOT / "static.toml",
    CHECKS_ROOT / "workspace.toml",
    CHECKS_ROOT / "boot.toml",
    CHECKS_ROOT / "arceos.toml",
    CHECKS_ROOT / "axvisor.toml",
    CHECKS_ROOT / "starry.toml",
)
STARRY_APPS_MANIFEST = CHECKS_ROOT / "starry-apps.toml"
RUNNER_PROFILES_MANIFEST = CHECKS_ROOT.parent / "runner-profiles.toml"
# Performance measurements live in one scope-clear `benchmarks.toml` manifest.
# Loading a manifest with this file name is the single authority that makes
# every check inside it a nightly benchmark that produces a performance report.
# ArceOS, AxVisor and Starry benchmarks share the file, but only
# `build_benchmarks_plan` owns their execution; each check's `group` selects
# the result matrix and report artifact prefix.
BENCHMARK_MANIFEST = CHECKS_ROOT / "benchmarks.toml"
ARCEOS_BENCHMARK_GROUP = "ArceOS"
AXVISOR_BENCHMARK_GROUP = "AxVisor"
STARRY_APPS_BENCHMARK_GROUP = "Starry Apps"
BENCHMARK_GROUPS = {
    ARCEOS_BENCHMARK_GROUP,
    AXVISOR_BENCHMARK_GROUP,
    STARRY_APPS_BENCHMARK_GROUP,
}
BENCHMARK_GROUP_OS = {
    ARCEOS_BENCHMARK_GROUP: "arceos",
    AXVISOR_BENCHMARK_GROUP: "axvisor",
    STARRY_APPS_BENCHMARK_GROUP: "starry",
}
# AxVisor scenarios that only run on the nightly schedule but produce no
# performance report. Keeping them in their own manifest stops the default main
# CI matrix from treating every `axvisor.toml` check as nightly coverage.
AXVISOR_NIGHTLY_MANIFEST = CHECKS_ROOT / "axvisor-nightly.toml"
BENCHMARK_MANIFEST_NAME = "benchmarks.toml"
# The main plan must resolve `tests/benchmarks/**` and AxVisor nightly
# changes to the checks that own those suite paths. Their `benchmark`/`nightly`
# phases and automatic nightly-only semantics keep them out of the default
# static/test matrices, so including the manifests only adds suite routing.
MAIN_PLAN_MANIFESTS = (
    *MAIN_MANIFESTS,
    STARRY_APPS_MANIFEST,
    AXVISOR_NIGHTLY_MANIFEST,
    BENCHMARK_MANIFEST,
)

SUPPORTED_PHASES = {"static", "test", "starry_apps", "benchmark", "nightly"}
TEST_GROUP_OUTPUT_PREFIXES = {
    "Workspace": "workspace",
    "ArceOS": "arceos",
    "Starry": "starry",
    "AxVisor": "axvisor",
}
SUPPORTED_IMPACT_TARGETS = {
    f"{os_name}:{arch}"
    for os_name in ("arceos", "starry", "axvisor")
    for arch in ("aarch64", "x86_64", "riscv64", "loongarch64")
}
CHECK_ID_PATTERN = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
ENV_NAME_PATTERN = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
SYSTEM_CATALOG_CHECK_ID = "check-system-test-catalog"
TOP_LEVEL_FIELDS = {
    "schema_version",
    "phase",
    "group",
    "default_runner",
    "defaults",
    "check",
}
CHECK_FIELDS = {
    "performance_artifact_prefix",
    "id",
    "name",
    "group",
    "runner",
    "command",
    "env",
    "required_base_branch",
    "fetch_depth",
    "timeout_minutes",
    "cache_key",
    "resource_group",
    "wifi_secrets",
    "apk_region",
    "apk_mirror",
    "upload_xtask_bin_artifact",
    "download_xtask_bin_artifact",
    "xtask_bin_artifact_name",
    "node_version",
    "events",
    "enable_boolean_input",
    "impact_targets",
    "impact_packages",
    "impact_paths",
    "pull_request_command",
    "suite",
}
REQUIRED_CHECK_FIELDS = {"id", "name"}
DEFAULTABLE_CHECK_FIELDS = CHECK_FIELDS - REQUIRED_CHECK_FIELDS - {"command", "suite"}
BOOLEAN_CHECK_FIELDS = {
    "upload_xtask_bin_artifact",
    "download_xtask_bin_artifact",
    "wifi_secrets",
}


class PlanError(ValueError):
    """Raised when a CI check manifest violates the planner contract."""


@dataclass(frozen=True)
class PlanContext:
    repository: str
    repository_owner: str
    event_name: str
    head_repository: str = ""
    base_ref: str = ""
    git_ref: str = ""
    enabled_boolean_inputs: frozenset[str] = frozenset()
    impact: CiImpact | None = None
    include_nightly: bool = False

    @property
    def uses_change_verification(self) -> bool:
        """Use the PR impact policy for its canonical topic push as well.

        Mainline, tags and unknown refs retain full verification. Runner trust
        is checked separately and is not changed by incremental selection.
        """
        return self.event_name == "pull_request" or (
            self.event_name == "push"
            and self.git_ref.startswith("refs/heads/")
            and self.git_ref not in {"refs/heads/dev", "refs/heads/main"}
            and (not self.head_repository or self.head_repository == self.repository)
        )


def _workspace_package_roots() -> dict[str, Path]:
    # Configuration tests run on the same checkout as the planner. Temporary
    # fixture workspaces must still resolve their own package identities.
    packages = os.environ.get("CI_TEST_WORKSPACE_PACKAGES")
    if packages and WORKSPACE_ROOT == Path(__file__).resolve().parents[2]:
        return {name: Path(path) for name, path in json.loads(packages).items()}
    return load_workspace_package_roots(WORKSPACE_ROOT)


def load_catalog(
    manifests: Iterable[Path],
    *,
    workspace_packages: Mapping[str, Path] | None = None,
) -> list[dict[str, Any]]:
    checks = load_check_documents(manifests)
    _validate_artifact_contract(checks)
    _validate_impact_contract(checks, workspace_packages)
    try:
        validate_suite_catalog(WORKSPACE_ROOT, checks)
    except SuiteRouteError as error:
        raise PlanError(str(error)) from error
    return checks


def load_check_documents(manifests: Iterable[Path]) -> list[dict[str, Any]]:
    """Parse and normalize the shared documents without loading product sources."""
    checks: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    runner_profiles = _load_runner_profiles(RUNNER_PROFILES_MANIFEST)

    for manifest in manifests:
        document = _load_manifest(manifest)
        phase = document["phase"]
        group = document["group"]
        default_runner = document.get("default_runner", GLOBAL_DEFAULT_RUNNER)
        # The manifest file name and phase are the only authority for the
        # automatic nightly / performance-report semantics; individual checks
        # no longer repeat `nightly_only` or `performance_report` booleans.
        is_benchmark_manifest = manifest.name == BENCHMARK_MANIFEST_NAME
        is_nightly_manifest = phase == "nightly"
        if default_runner not in runner_profiles:
            raise PlanError(
                f"{manifest} references unknown default_runner '{default_runner}'"
            )
        manifest_defaults = document.get("defaults", {})
        if not isinstance(manifest_defaults, dict):
            raise PlanError(f"{manifest} defaults must be a table")
        unknown_default_fields = set(manifest_defaults) - DEFAULTABLE_CHECK_FIELDS
        if unknown_default_fields:
            raise PlanError(
                f"{manifest} defaults has unsupported fields: "
                f"{sorted(unknown_default_fields)}"
            )
        for index, raw_check in enumerate(document["check"], start=1):
            location = f"{manifest}:{index}"
            if not isinstance(raw_check, dict):
                raise PlanError(f"{location} must be a table")
            merged_raw = {**manifest_defaults, **raw_check}
            check = _validate_check(
                merged_raw,
                location,
                runner_profiles,
                default_runner,
                phase,
            )
            check_id = check["id"]
            if check_id in seen_ids:
                raise PlanError(f"duplicate check id '{check_id}' at {location}")
            seen_ids.add(check_id)
            check["phase"] = phase
            # A shared manifest can route checks to different matrix groups.
            check["group"] = check.get("group", group)
            check["manifest_group"] = group
            check["source"] = str(manifest.relative_to(WORKSPACE_ROOT))
            if is_benchmark_manifest:
                _validate_benchmark_command(check, location)
                check["benchmark"] = True
                check["nightly_only"] = True
                check["performance_report"] = True
            elif is_nightly_manifest:
                check["nightly_only"] = True
            checks.append(check)

    return checks


def build_main_plan(context: PlanContext) -> dict[str, Any]:
    checks = load_catalog(MAIN_PLAN_MANIFESTS)
    context = _resolve_input_fallbacks(checks, context)
    return _build_main_plan(checks, context)


def _build_main_plan(
    checks: list[dict[str, Any]], context: PlanContext
) -> dict[str, Any]:
    suite_only = bool(
        context.uses_change_verification
        and context.impact is not None
        and context.impact.exclusive
        and context.impact.test_suite_paths
    )
    if suite_only:
        scoped_checks = [
            check for check in checks
            if check["id"] == SYSTEM_CATALOG_CHECK_ID
            or check.get("impact_paths")
            or any(is_system_suite(check, suite) for suite in check.get("suite", ()))
        ]
        impact_rows = _plan_phase(scoped_checks, "test", context)
        suite_rows = _plan_suite_rows(checks, context, {row["id"] for row in impact_rows})
        test_rows = impact_rows + suite_rows
        # Keep Preflight for nightly-only edits and whenever a selected test
        # needs its xtask binary artifact.
        static_rows = []
        if (
            not any(row["group"] != "Workspace" for row in test_rows)
            or any(row["download_xtask_bin_artifact"] for row in test_rows)
        ):
            static_rows = _plan_phase(checks, "static", context)
    else:
        static_rows = _plan_phase(checks, "static", context)
        impact_rows = _plan_phase(checks, "test", context)
        test_rows = impact_rows + _plan_suite_rows(
            checks, context, {row["id"] for row in impact_rows}
        )
    if not test_rows and not suite_only:
        raise PlanError("main CI must resolve to a non-empty test matrix")
    if not suite_only and not static_rows:
        raise PlanError("main CI must resolve to a non-empty static matrix")
    outputs = {
        "static_matrix": {"include": static_rows},
        "static_required": bool(static_rows),
    }
    outputs.update(_build_test_group_outputs(test_rows))
    outputs["container_images"] = (
        matrix_images(static_rows + test_rows, context.impact.changed_paths)
        if context.uses_change_verification and context.impact is not None
        else sorted(IMAGES)
    )
    return outputs


def _build_test_group_outputs(
    test_rows: list[dict[str, Any]],
) -> dict[str, Any]:
    rows_by_group = {group: [] for group in TEST_GROUP_OUTPUT_PREFIXES}
    for row in test_rows:
        group = row["group"]
        if group not in rows_by_group:
            raise PlanError(
                f"test row '{row['id']}' uses unsupported group '{group}'"
            )
        rows_by_group[group].append(row)

    outputs = {}
    for group, prefix in TEST_GROUP_OUTPUT_PREFIXES.items():
        rows = rows_by_group[group]
        outputs[f"{prefix}_matrix"] = {"include": rows}
        outputs[f"{prefix}_required"] = bool(rows)
    return outputs


def build_starry_apps_plan(
    context: PlanContext,
    apps: tuple[str, ...] = (),
    arches: tuple[str, ...] = (),
) -> dict[str, dict[str, list[dict[str, Any]]]]:
    # Starry Apps owns application smoke, NixOS and optional Clippy coverage.
    # Performance checks are owned by the separate Benchmarks workflow.
    checks = load_catalog((STARRY_APPS_MANIFEST,))
    app_rows = _plan_phase(checks, "starry_apps", context)
    if apps or arches:
        if context.event_name != "workflow_dispatch":
            raise PlanError("Starry app selection is only allowed for manual runs")
        app_rows = _select_starry_apps(app_rows, apps, arches)
    if not app_rows:
        raise PlanError("Starry Apps must resolve to a non-empty matrix")
    return {
        "starry_apps_matrix": {"include": app_rows},
    }


def _select_starry_apps(
    rows: list[dict[str, Any]], apps: tuple[str, ...], arches: tuple[str, ...]
) -> list[dict[str, Any]]:
    # Preserve the entire runner/container binding of specialized commands.
    # They are never extras to append to a different explicitly selected app.
    templates = {}
    dedicated: dict[str, dict[str, dict[str, Any]]] = {}
    independent = []
    targets = {}
    for row in rows:
        target = _starry_app_target(row)
        if target is None:
            independent.append(row)
            continue
        arch, name = target
        slots = templates if name is None else dedicated.setdefault(name, {})
        if arch in slots:
            raise PlanError(f"Duplicate Starry app route for {name or '--all'} on {arch}")
        slots[arch] = row
        targets[row["id"]] = arch

    unknown = set(arches) - templates.keys()
    if unknown:
        raise PlanError(f"Unknown Starry app architectures: {sorted(unknown)}")
    selected_arches = arches or tuple(templates)
    if not apps:
        return [
            row for row in rows
            if row["id"] not in targets or targets[row["id"]] in selected_arches
        ]

    selected = []
    app_root = WORKSPACE_ROOT / "apps/starry"
    for index, app in enumerate(dict.fromkeys(apps)):
        if not re.fullmatch(r"[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*", app) or any(
            part in {".", ".."} for part in app.split("/")
        ):
            raise PlanError(f"Invalid Starry app name: {app!r}")
        if app in dedicated:
            supported = [arch for arch in selected_arches if arch in dedicated[app]]
            if not supported or (arches and len(supported) != len(selected_arches)):
                raise PlanError(f"No dedicated Starry app route for {app!r} on {selected_arches}")
            selected.extend(dedicated[app][arch] for arch in supported)
            continue
        case = app_root / app
        if not case.is_dir() or not case.resolve().is_relative_to(app_root.resolve()):
            raise PlanError(f"Unknown Starry app: {app}")
        # Manual matrix expansion only intersects declared targets. Eligibility,
        # capabilities and preparation are resolved once by the app runner.
        supported = [arch for arch in selected_arches if (case / f"qemu-{arch}.toml").is_file()]
        if not supported or (arches and len(supported) != len(selected_arches)):
            raise PlanError(f"Starry app {app!r} does not support the selected architectures: {list(selected_arches)}")
        for arch in supported:
            row = dict(templates[arch])
            row.update(
                id=f"{row['id']}-app-{index}",
                name=f"QEMU {arch} · {app}",
                command=shlex.join(["cargo", "xtask", "app", "qemu", "--os", "starry", "--app", app, "--arch", arch]),
            )
            selected.append(row)
    return selected + independent


def _starry_app_target(row: dict[str, Any]) -> tuple[str, str | None] | None:
    # A dedicated runner may wrap the invocation in a multi-line container script.
    prefix = "cargo xtask app qemu "
    invocations = [
        line.strip() for line in row["command"].splitlines()
        if line.strip().startswith(prefix)
    ]
    if not invocations:
        return None
    if len(invocations) != 1:
        raise PlanError(f"Ambiguous app command in {row['id']}")
    try:
        args = shlex.split(invocations[0])
        if args[args.index("--os") + 1] != "starry" or ("--all" in args) == ("--app" in args):
            raise ValueError("expected --os starry and one of --app or --all")
        return args[args.index("--arch") + 1], None if "--all" in args else args[args.index("--app") + 1]
    except (ValueError, IndexError) as error:
        raise PlanError(f"Invalid app route in {row['id']}: {error}") from error


def build_axvisor_nightly_plan(context: PlanContext) -> dict[str, Any]:
    if context.event_name not in {"schedule", "workflow_dispatch"}:
        raise PlanError("AxVisor nightly requires schedule or workflow_dispatch")
    context = replace(context, include_nightly=True)
    rows = [
        _normalize_check(check, context)
        for check in load_catalog((AXVISOR_NIGHTLY_MANIFEST,))
        if _is_enabled(check, context)
    ]
    if not rows:
        raise PlanError("AxVisor nightly must resolve to a non-empty matrix")
    return {"axvisor_matrix": {"include": rows}}


def build_benchmarks_plan(context: PlanContext) -> dict[str, Any]:
    if context.event_name not in {"schedule", "workflow_dispatch"}:
        raise PlanError("Benchmarks require schedule or workflow_dispatch")
    context = replace(context, include_nightly=True)
    checks = load_catalog((BENCHMARK_MANIFEST,))
    rows = [
        _normalize_check(check, context)
        for check in checks
        if _is_enabled(check, context)
    ]
    unknown_groups = sorted({check["group"] for check in checks} - BENCHMARK_GROUPS)
    if unknown_groups:
        raise PlanError(
            "Benchmarks contain unsupported groups: " + ", ".join(unknown_groups)
        )

    arceos_rows = [
        row for row in rows if row["group"] == ARCEOS_BENCHMARK_GROUP
    ]
    axvisor_rows = [
        row for row in rows if row["group"] == AXVISOR_BENCHMARK_GROUP
    ]
    starry_rows = [
        row for row in rows if row["group"] == STARRY_APPS_BENCHMARK_GROUP
    ]
    starry_qemu_rows = [
        row for row in starry_rows if "board" not in row["runs_on"]
    ]
    starry_board_rows = [
        row for row in starry_rows if "board" in row["runs_on"]
    ]
    if not all((arceos_rows, axvisor_rows, starry_qemu_rows, starry_board_rows)):
        raise PlanError(
            "Benchmarks must resolve to non-empty ArceOS, AxVisor, Starry QEMU "
            "and Starry board matrices"
        )

    return {
        "arceos_performance_matrix": {"include": arceos_rows},
        "axvisor_performance_matrix": {"include": axvisor_rows},
        "starry_performance_matrix": {"include": starry_qemu_rows},
        "starry_board_performance_matrix": {"include": starry_board_rows},
    }


def write_github_outputs(outputs: dict[str, Any], output_file: Path) -> None:
    with output_file.open("a", encoding="utf-8") as output:
        for name, value in outputs.items():
            encoded = json.dumps(value, separators=(",", ":"))
            output.write(f"{name}={encoded}\n")


def _load_manifest(manifest: Path) -> dict[str, Any]:
    if not manifest.is_file():
        raise PlanError(f"missing CI check manifest: {manifest}")
    with manifest.open("rb") as source:
        document = tomllib.load(source)

    unknown_fields = set(document) - TOP_LEVEL_FIELDS
    if unknown_fields:
        raise PlanError(
            f"{manifest} has unknown top-level fields: {sorted(unknown_fields)}"
        )
    if document.get("schema_version") != 3:
        raise PlanError(f"{manifest} must declare schema_version = 3")
    phase = document.get("phase")
    if phase not in SUPPORTED_PHASES:
        raise PlanError(f"{manifest} has an unsupported phase")
    group = document.get("group")
    if not isinstance(group, str) or not group.strip():
        raise PlanError(f"{manifest} must declare a non-empty group")
    if phase == "test" and group not in TEST_GROUP_OUTPUT_PREFIXES:
        raise PlanError(f"{manifest} has unsupported test group '{group}'")
    if not isinstance(document.get("check"), list) or not document["check"]:
        raise PlanError(f"{manifest} must contain at least one [[check]] entry")
    return document


def _validate_check(
    raw_check: Any,
    location: str,
    runner_profiles: dict[str, dict[str, Any]] | None = None,
    default_runner: str = GLOBAL_DEFAULT_RUNNER,
    phase: str = "test",
) -> dict[str, Any]:
    if not isinstance(raw_check, dict):
        raise PlanError(f"{location} check entry must be a table")
    unknown_fields = set(raw_check) - CHECK_FIELDS
    if unknown_fields:
        raise PlanError(f"{location} has unknown fields: {sorted(unknown_fields)}")
    missing_fields = REQUIRED_CHECK_FIELDS - set(raw_check)
    if missing_fields:
        raise PlanError(f"{location} is missing fields: {sorted(missing_fields)}")

    profiles = runner_profiles or _load_runner_profiles(RUNNER_PROFILES_MANIFEST)
    runner = raw_check.get("runner", default_runner)
    if not isinstance(runner, str) or not runner:
        raise PlanError(f"{location} field 'runner' must be a non-empty string")
    if runner not in profiles:
        raise PlanError(f"{location} references unknown runner profile '{runner}'")

    check = {key: value for key, value in raw_check.items() if key != "runner"}
    check.update(profiles[runner])
    check["runner"] = runner
    for field in ("id", "name", "command"):
        if field not in check:
            continue
        if not isinstance(check[field], str) or not check[field].strip():
            raise PlanError(f"{location} field '{field}' must be a non-empty string")
    check["name"] = check["name"].strip()
    if CHECK_ID_PATTERN.fullmatch(check["id"]) is None:
        raise PlanError(f"{location} field 'id' must use lowercase kebab-case")
    group = check.get("group")
    if group is not None and (not isinstance(group, str) or not group.strip()):
        raise PlanError(f"{location} field 'group' must be a non-empty string")
    apk_mirror = check.get("apk_mirror")
    if apk_mirror is not None and (
        not isinstance(apk_mirror, str) or not apk_mirror.strip()
    ):
        raise PlanError(
            f"{location} field 'apk_mirror' must be a non-empty string when set"
        )
    runs_on = check["runs_on"]
    required_base = check.get("required_base_branch")
    if required_base is not None and (
        not isinstance(required_base, str) or not required_base
    ):
        raise PlanError(
            f"{location} field 'required_base_branch' must be a non-empty string"
        )

    for field in BOOLEAN_CHECK_FIELDS:
        value = check.get(field)
        if value is not None and not isinstance(value, bool):
            raise PlanError(f"{location} field '{field}' must be boolean")

    timeout = check.get("timeout_minutes", 360)
    if not isinstance(timeout, int) or timeout <= 0:
        raise PlanError(f"{location} timeout_minutes must be positive")

    fetch_depth = str(check.get("fetch_depth", "1"))
    if (
        fetch_depth not in {"full", "incremental"}
        and re.fullmatch(r"0|[1-9][0-9]*", fetch_depth) is None
    ):
        raise PlanError(
            f"{location} fetch_depth must be 'full', 'incremental', or a non-negative integer"
        )

    events = check.get("events")
    if events is not None and (
        not isinstance(events, list)
        or not events
        or any(not isinstance(event, str) or not event for event in events)
    ):
        raise PlanError(f"{location} events must be a non-empty string array")
    boolean_input = check.get("enable_boolean_input")
    if boolean_input is not None and (
        not isinstance(boolean_input, str) or not boolean_input
    ):
        raise PlanError(f"{location} enable_boolean_input must be a non-empty string")

    cache_key = check.get("cache_key", "")
    if not isinstance(cache_key, str):
        raise PlanError(f"{location} cache_key must be a string")
    if "self-hosted" in runs_on and cache_key:
        raise PlanError(f"{location} self-hosted checks must use an empty cache_key")

    resource_group = check.get("resource_group", "")
    if not isinstance(resource_group, str) or (
        resource_group and CHECK_ID_PATTERN.fullmatch(resource_group) is None
    ):
        raise PlanError(f"{location} resource_group must use lowercase kebab-case")
    if resource_group and "board" not in runs_on:
        raise PlanError(f"{location} resource_group requires a board runner")

    node_version = check.get("node_version", "")
    if not isinstance(node_version, str) or (
        node_version and re.fullmatch(r"\d+(?:\.\d+){0,2}", node_version) is None
    ):
        raise PlanError(
            f"{location} node_version must be a Node version like '24' or '24.11.1'"
        )

    artifact_name = check.get("xtask_bin_artifact_name")
    if artifact_name is not None and (
        not isinstance(artifact_name, str) or not artifact_name
    ):
        raise PlanError(
            f"{location} xtask_bin_artifact_name must be a non-empty string"
        )
    if check.get("upload_xtask_bin_artifact") and check.get(
        "download_xtask_bin_artifact"
    ):
        raise PlanError(f"{location} cannot both upload and download the artifact")

    impact_targets = check.get("impact_targets")
    if impact_targets is not None:
        _validate_string_array(impact_targets, "impact_targets", location)
        unsupported_targets = set(impact_targets) - SUPPORTED_IMPACT_TARGETS
        if unsupported_targets:
            raise PlanError(
                f"{location} has unsupported impact_targets: {sorted(unsupported_targets)}"
            )

    impact_packages = check.get("impact_packages")
    if impact_packages is not None:
        _validate_string_array(impact_packages, "impact_packages", location)

    impact_paths = check.get("impact_paths")
    if impact_paths is not None:
        _validate_string_array(impact_paths, "impact_paths", location)
        for raw_path in impact_paths:
            path = Path(raw_path)
            if path.is_absolute() or ".." in path.parts:
                raise PlanError(
                    f"{location} impact_paths must use relative repository paths: {raw_path}"
                )

    pull_request_command = check.get("pull_request_command")
    if pull_request_command is not None and (
        not isinstance(pull_request_command, str) or not pull_request_command.strip()
    ):
        raise PlanError(f"{location} pull_request_command must be a non-empty string")

    suite = check.get("suite")
    if suite is not None:
        _validate_suite_registrations(suite, phase, location)
    system = [item for item in suite or () if is_system_suite({"phase": phase}, item)]
    if system:
        if len(system) != len(suite):
            raise PlanError(f"{location} cannot mix system and non-system suites")
        if "command" in check or pull_request_command is not None:
            raise PlanError(f"{location} system suite cannot declare a command override")
        board_runner = is_board_runner(check)
        if any(item["kind"].endswith("-board") != board_runner for item in system):
            raise PlanError(
                f"{location} physical board runners and board system suites must be paired"
            )
        if board_runner and check.get("fallback_environment"):
            raise PlanError(f"{location} board system suite cannot fall back to a hosted VM")
    elif "command" not in check:
        raise PlanError(f"{location} must declare a command or system suites")

    env = check.get("env", {})
    if not isinstance(env, dict) or any(
        ENV_NAME_PATTERN.fullmatch(key) is None
        or not isinstance(value, str)
        or "\0" in value
        for key, value in env.items()
    ):
        raise PlanError(f"{location} env must map environment names to strings")

    return check


def _validate_benchmark_command(check: dict[str, Any], location: str) -> None:
    group = check["group"]
    expected_os = BENCHMARK_GROUP_OS.get(group)
    if expected_os is None:
        raise PlanError(f"{location} has unsupported benchmark group '{group}'")
    command = check["command"].strip()
    test_name = r"[a-z0-9]+(?:-[a-z0-9]+)*"
    if expected_os == "starry":
        if not re.fullmatch(
            rf"cargo xtask benchmark --os linux --test ({test_name})\n"
            r"cargo xtask benchmark --os starry --test \1",
            command,
        ):
            raise PlanError(
                f"{location} requires two canonical benchmark commands, "
                "Linux then StarryOS with the same --test name"
            )
    elif not re.fullmatch(rf"cargo xtask benchmark --os {expected_os} --test {test_name}", command):
        raise PlanError(
            f"{location} command must be a single canonical "
            f"`cargo xtask benchmark --os {expected_os} --test <name>` invocation"
        )


def _load_runner_profiles(manifest: Path) -> dict[str, dict[str, Any]]:
    try:
        return load_runner_profiles(manifest)
    except RunnerProfileError as error:
        raise PlanError(str(error)) from error


def _validate_suite_registrations(suite: Any, phase: str, location: str) -> None:
    if not isinstance(suite, list) or not suite:
        raise PlanError(f"{location} suite must be a non-empty table array")
    system_groups = set()
    for index, registration in enumerate(suite, start=1):
        suite_location = f"{location} suite {index}"
        if not isinstance(registration, dict):
            raise PlanError(f"{suite_location} must be a table")
        kind = registration.get("kind")
        if not isinstance(kind, str) or kind not in SUPPORTED_SUITE_KINDS:
            raise PlanError(f"{suite_location} has an unsupported kind")
        system = is_system_suite({"phase": phase}, registration)
        fields = SYSTEM_SUITE_FIELDS if system else SUITE_FIELDS
        if kind in KTEST_SUITE_KINDS:
            if phase != "benchmark":
                raise PlanError(f"{suite_location} ktest kind is only for benchmarks")
            fields = KTEST_SUITE_FIELDS
        unknown_fields = set(registration) - fields
        if unknown_fields:
            raise PlanError(
                f"{suite_location} has unknown fields: {sorted(unknown_fields)}"
            )
        is_qemu = kind.endswith("-qemu")
        arch = registration.get("arch")
        board = registration.get("board")
        if is_qemu and (not isinstance(arch, str) or arch not in ARCH_TARGETS):
            raise PlanError(f"{suite_location} must declare a supported arch")
        if not is_qemu and (not isinstance(board, str) or not board):
            raise PlanError(f"{suite_location} must declare a non-empty board")
        if is_qemu and board is not None:
            raise PlanError(f"{suite_location} qemu registration cannot declare board")
        if not is_qemu and arch is not None:
            raise PlanError(f"{suite_location} board registration cannot declare arch")
        if system:
            if phase not in {"test", "nightly"}:
                raise PlanError(f"{suite_location} system suite requires a test or nightly manifest")
            resource = registration.get("resource", "default")
            if not isinstance(resource, str) or CHECK_ID_PATTERN.fullmatch(resource) is None:
                raise PlanError(f"{suite_location} must use a kebab-case resource")
            expected_tier = "nightly" if phase == "nightly" else None
            if registration.get("tier") != expected_tier:
                raise PlanError(f"{suite_location} tier must match the manifest phase")
            key = SystemRoute.from_registration(registration)
            if key in system_groups:
                raise PlanError(f"{suite_location} duplicates a system group")
            system_groups.add(key)
        cases = registration.get("cases")
        if cases is not None:
            _validate_string_array(cases, "cases", suite_location)


def _validate_string_array(value: Any, field: str, location: str) -> None:
    if (
        not isinstance(value, list)
        or not value
        or any(not isinstance(item, str) or not item for item in value)
        or len(set(value)) != len(value)
    ):
        raise PlanError(f"{location} {field} must be a unique non-empty string array")


def _validate_artifact_contract(checks: list[dict[str, Any]]) -> None:
    main_checks = [check for check in checks if check["phase"] in {"static", "test"}]
    if not main_checks:
        return

    producers = [
        check for check in main_checks if check.get("upload_xtask_bin_artifact", False)
    ]
    if len(producers) != 1 or producers[0]["phase"] != "static":
        raise PlanError(
            "main CI must define exactly one static xtask artifact producer"
        )

    producer_name = producers[0].get("xtask_bin_artifact_name", "tg-xtask-bin")
    for check in main_checks:
        if not check.get("download_xtask_bin_artifact", False):
            continue
        consumer_name = check.get("xtask_bin_artifact_name", "tg-xtask-bin")
        if consumer_name != producer_name:
            raise PlanError(
                f"check '{check['id']}' consumes unknown artifact '{consumer_name}'"
            )


def _validate_impact_contract(
    checks: list[dict[str, Any]], workspace_packages: Mapping[str, Path] | None
) -> None:
    for check in checks:
        impact_packages = check.get("impact_packages", ())
        if impact_packages:
            if workspace_packages is None:
                workspace_packages = _workspace_package_roots()
            unknown_packages = set(impact_packages) - workspace_packages.keys()
            if unknown_packages:
                raise PlanError(
                    f"{check['source']}: check '{check['id']}' has unknown workspace "
                    f"packages in impact_packages: {', '.join(sorted(unknown_packages))}"
                )
        if check["phase"] in {"static", "test"} and not check.get("impact_targets"):
            scope = [Path(path) for path in check.get("impact_paths", ())]
            if impact_packages:
                assert workspace_packages is not None
                scope.extend(workspace_packages[package] for package in impact_packages)
            if scope and all(
                path.is_relative_to("apps") or path.is_relative_to("tests/benchmarks")
                for path in scope
            ):
                raise PlanError(
                    f"check '{check['id']}' has application/benchmark-only impact; "
                    "use the corresponding scheduled workflow"
                )
        if check["phase"] != "test" or check["group"] == "Workspace":
            continue
        if not check.get("impact_targets") and not impact_packages:
            raise PlanError(
                f"test check '{check['id']}' must declare impact_targets or impact_packages"
            )


def _plan_phase(
    checks: list[dict[str, Any]], phase: str, context: PlanContext
) -> list[dict[str, Any]]:
    return [
        _normalize_check(check, context)
        for check in checks
        if check["phase"] == phase
        and _is_enabled(check, context)
        and _matches_impact(check, context)
    ]


def _resolve_input_fallbacks(
    checks: list[dict[str, Any]], context: PlanContext
) -> PlanContext:
    impact = context.impact
    if impact is None or impact.full or not impact.input_selections:
        return context

    resolved = []
    fallback_inputs = []
    for selection in impact.input_selections:
        if any(check_matches_input(check, selection) for check in checks):
            resolved.append(selection)
            continue
        os_name = selection.partition(":")[0]
        fallback = f"{os_name}:all"
        resolved.append(fallback)
        fallback_inputs.append(selection)
    if not fallback_inputs:
        return context

    reason = (
        f"{impact.reason}; unmatched precise inputs fell back to OS-wide: "
        f"{', '.join(fallback_inputs)}"
    )
    resolved_impact = replace(
        impact,
        reason=reason,
        input_selections=tuple(sorted(set(resolved))),
    )
    return replace(context, impact=resolved_impact)


def _plan_suite_rows(
    checks: list[dict[str, Any]],
    context: PlanContext,
    selected_check_ids: set[str] | None = None,
) -> list[dict[str, Any]]:
    impact = context.impact
    if (
        not context.uses_change_verification
        or impact is None
        or impact.full
        or not impact.test_suite_paths
    ):
        return []

    suite_paths = tuple(
        path
        for path in impact.test_suite_paths
        if system_suite_os(Path(path)) is None
        and test_suite_os(Path(path)) not in impact.affected_oses
    )
    if not suite_paths:
        return []
    try:
        selections = resolve_suite_selections(WORKSPACE_ROOT, checks, suite_paths)
    except SuiteRouteError as error:
        raise PlanError(str(error)) from error

    selected = selected_check_ids or set()
    checks_by_id = {check["id"]: check for check in checks}
    rows = []
    for selection in selections:
        template = checks_by_id[selection.template_id]
        # A package-triggered run already covers its suite. A precise OS
        # input alone can still require a separate case command.
        if selection.template_id in selected and set(
            template.get("impact_packages", ())
        ).intersection(impact.affected_packages):
            continue
        if template.get("nightly_only", False) and not context.include_nightly:
            continue
        if not _is_enabled(template, context):
            if _unavailability_reason(template, context):
                continue
            raise PlanError(
                f"test suite path `{selection.source_path}` requires unavailable "
                f"check '{selection.template_id}'"
            )
        rows.append(_normalize_suite_selection(template, selection, context))
    return rows


def _normalize_suite_selection(
    template: dict[str, Any],
    selection: SuiteSelection,
    context: PlanContext,
) -> dict[str, Any]:
    row = _normalize_check(template, context)
    # Change verification runs the check's complete
    # `pull_request_command` instead of the exact suite command. Both commands
    # already contain their own prerequisites, so the normalized command is kept
    # as-is instead of being replaced or concatenated with the selection.
    if not _incremental_command_override(template, context):
        row["command"] = _with_check_env(template, selection.command)
    row.update(
        {
            "id": selection.row_id,
            "name": selection.leaf_name,
            "template_id": selection.template_id,
            "upload_xtask_bin_artifact": False,
            "download_xtask_bin_artifact": False,
        }
    )
    return row


def _is_enabled(check: dict[str, Any], context: PlanContext) -> bool:
    if check.get("nightly_only", False) and not context.include_nightly:
        return False
    if _unavailability_reason(check, context):
        return False

    required_base = check.get("required_base_branch")
    if required_base and (
        context.event_name != "pull_request" or context.base_ref != required_base
    ):
        return False

    events = check.get("events", [])
    boolean_input = check.get("enable_boolean_input")
    if events or boolean_input:
        event_matches = context.event_name in events
        input_matches = boolean_input in context.enabled_boolean_inputs
        if not event_matches and not input_matches:
            return False

    return True


def _unavailability_reason(check: dict[str, Any], context: PlanContext) -> str:
    required_owner = check.get("required_owner")
    if required_owner and context.repository_owner != required_owner:
        return f"requires workflow repository owner '{required_owner}'"
    if _is_fork_pull_request(context) and check.get("wifi_secrets", False):
        return "Wi-Fi repository secrets are unavailable to fork pull requests"
    if not _runner_is_available(check, context):
        return "self-hosted runner is not allowed for this pull request"
    return ""


def _is_fork_pull_request(context: PlanContext) -> bool:
    return context.event_name == "pull_request" and (
        context.head_repository.casefold() != context.repository.casefold()
    )


def _runner_is_available(check: dict[str, Any], context: PlanContext) -> bool:
    if (
        "self-hosted" not in check.get("runs_on", ())
        or _allows_self_hosted(check, context)
    ):
        return True
    return "fallback_environment" in check


def _allows_self_hosted(check: dict[str, Any], context: PlanContext) -> bool:
    if context.event_name != "pull_request":
        return True
    if not context.head_repository:
        return False
    if not _is_fork_pull_request(context):
        return True
    return bool(
        context.repository.casefold() == UPSTREAM_REPOSITORY
        and context.repository_owner == "rcore-os"
        and check.get("required_owner") == "rcore-os"
        and check.get("allow_fork_pull_request", False)
        and {"self-hosted", "board"}.issubset(check.get("runs_on", ()))
    )


def _matches_impact_os_fallback(check: dict[str, Any], selection: str) -> bool:
    """Match an OS-wide input fallback to a check with impact targets only."""
    os_name, separator, remainder = selection.partition(":")
    if not separator or remainder != "all":
        return False
    return any(
        target.partition(":")[0] == os_name
        for target in check.get("impact_targets", ())
    )


def _matches_impact(check: dict[str, Any], context: PlanContext) -> bool:
    impact = context.impact
    if not context.uses_change_verification or impact is None or impact.full:
        return True

    impact_targets = set(check.get("impact_targets", ()))
    impact_packages = set(check.get("impact_packages", ()))
    impact_paths = tuple(Path(path) for path in check.get("impact_paths", ()))
    if not impact_targets and not impact_packages and not impact_paths:
        return True
    if impact_paths and any(
        Path(changed) == prefix or prefix in Path(changed).parents
        for changed in impact.changed_paths
        for prefix in impact_paths
    ):
        return True

    routes = [
        suite["kind"].split("-", maxsplit=1)
        for suite in check.get("suite", ())
        if is_system_suite(check, suite)
    ]
    if routes:
        # A verified, modification-only diff in one environment cannot
        # require a different runner. Shared roots and renames stay broad.
        since = impact.system_since
        if since is not None:
            root = SYSTEM_SUITE_ROOTS[since.os_name]
            for env in ("qemu", "board"):
                if all(Path(p).is_relative_to(root / env) for p in impact.changed_paths):
                    return any(os == since.os_name and kind == env for os, kind in routes)
        system_oses = {os for os, _ in routes}
        # Some checks run a second OS or consume it as a guest. An edit to
        # either system tree must not bypass the combined check.
        system_oses.update(target.partition(":")[0] for target in impact_targets)
        if any(system_suite_os(Path(path)) in system_oses for path in impact.test_suite_paths):
            return True

    if any(
        target.partition(":")[0] in impact.affected_oses for target in impact_targets
    ):
        return True
    input_matches = any(
        check_matches_input(check, selection) for selection in impact.input_selections
    )
    if input_matches:
        return True
    if impact.input_selections:
        if any(
            _matches_impact_os_fallback(check, selection)
            for selection in impact.input_selections
        ):
            return True
        return bool(impact_packages.intersection(impact.affected_packages))

    return bool(
        impact_targets.intersection(impact.targets)
        or impact_packages.intersection(impact.affected_packages)
    )


def _incremental_command_override(
    check: dict[str, Any], context: PlanContext
) -> str | None:
    """Returns a check's complete change-verification command, if it applies.

    The declared value is a complete replacement for the check's regular
    `command`, not a prefix to be combined with another command.
    """
    if (
        not context.uses_change_verification
        or context.impact is None
        or context.impact.full
    ):
        return None
    return check.get("pull_request_command")


def _normalize_check(check: dict[str, Any], context: PlanContext) -> dict[str, Any]:
    runs_on = list(check["runs_on"])
    environment = check["environment"]
    fallback = bool(
        check.get("self_hosted_owner")
        and (
            context.repository_owner != check["self_hosted_owner"]
            or not _allows_self_hosted(check, context)
        )
    )
    if fallback:
        runs_on = ["ubuntu-latest"]
        environment = check["fallback_environment"]

    system_since = _system_since_for_check(check, context)
    fetch_depth = str(check.get("fetch_depth", "incremental" if system_since else "1"))
    if fetch_depth == "full":
        fetch_depth = "2" if "self-hosted" in runs_on and not fallback else "0"
    elif fetch_depth == "incremental":
        fetch_depth = os.environ.get("CI_INCREMENTAL_FETCH_DEPTH", "50")
        if re.fullmatch(r"[1-9][0-9]*", fetch_depth) is None:
            raise PlanError("CI_INCREMENTAL_FETCH_DEPTH must be a positive integer")

    container_image = "" if environment == "host" else environment
    for suite in check.get("suite", []):
        if suite["kind"] == "starry-qemu" and environment == "base":
            container_image = f"starry-{suite['arch']}"

    download_xtask = check.get("download_xtask_bin_artifact", False)
    if fallback and check["phase"] == "test":
        download_xtask = True

    command = _check_command(check, context, system_since)

    return {
        "id": check["id"],
        "name": check["name"],
        "group": check["group"],
        "runs_on": runs_on,
        "allow_fork_pull_request": check.get("allow_fork_pull_request", False),
        "container_image": container_image,
        "command": _with_check_env(check, command),
        "cache_key": check.get("cache_key", ""),
        "node_version": check.get("node_version", ""),
        "resource_group": "" if fallback else check.get("resource_group", ""),
        # Preserve an unspecified region until the runner environment is known.
        "apk_region": "us" if fallback else check.get("apk_region", ""),
        "apk_mirror": "" if fallback else check.get("apk_mirror", ""),
        "wifi_secrets": check.get("wifi_secrets", False),
        "fetch_depth": fetch_depth,
        "timeout_minutes": check.get("timeout_minutes", 360),
        "require_kvm": check.get("require_kvm", False),
        "performance_report": check.get("performance_report", False),
        "performance_artifact_prefix": check.get(
            "performance_artifact_prefix",
            f"{check['group'].lower().replace(' ', '-')}-nightly-performance",
        ),
        "upload_xtask_bin_artifact": check.get("upload_xtask_bin_artifact", False),
        "download_xtask_bin_artifact": download_xtask,
        "xtask_bin_artifact_name": check.get("xtask_bin_artifact_name", "tg-xtask-bin"),
        "source": check["source"],
    }


def _system_since_for_check(check: dict[str, Any], context: PlanContext) -> SystemSince | None:
    if not context.uses_change_verification or context.impact is None or context.impact.full:
        return None
    since = context.impact.system_since
    if since is not None and any(
        is_system_suite(check, suite) and suite["kind"].startswith(f"{since.os_name}-")
        for suite in check.get("suite", ())
    ):
        return since
    return None


def _check_command(
    check: dict[str, Any], context: PlanContext | None, system_since: SystemSince | None = None
) -> str:
    override = _incremental_command_override(check, context) if context is not None else None
    if override is not None:
        return override
    if "command" in check:
        return check["command"]
    groups = [
        _system_suite_command(suite, system_since, explicit_tier=context is None)
        for suite in check["suite"]
    ]
    if len(groups) == 1:
        return groups[0]
    # This script runs under bash -e. Accumulate independent group failures
    # instead of exiting before the remaining groups can run.
    lines = ["status=0"]
    for command in groups:
        label = shlex.quote(command)
        lines.extend((
            f"echo {shlex.quote(f'==> {command}')}",
            f"{command} || {{ code=$?; printf '::error::System group failed (exit %s): %s\\n' "
            f"\"$code\" {label}; status=1; }}",
        ))
    return "\n".join([*lines, 'exit "$status"'])


def _system_suite_command(
    suite: dict[str, Any], since: SystemSince | None, *, explicit_tier: bool = False
) -> str:
    route = SystemRoute.from_registration(suite)
    target_flag = "--arch" if route.env == "qemu" else "--board"
    args = [
        "cargo", "xtask", "test", route.env, "--os", route.os,
        target_flag, route.target, "--resource", route.resource,
    ]
    if explicit_tier or "tier" in suite:
        args.extend(("--tier", route.tier))
    # Rust owns case matching and broadens selection if the runner cannot
    # diff this commit, or if a changed file is shared or lacks an owner.
    if since is not None and since.os_name == route.os:
        args.extend(("--since", since.base_commit))
    return shlex.join(args)


def _with_check_env(check: dict[str, Any], command: str) -> str:
    exports = [
        f"export {key}={shlex.quote(value)}"
        for key, value in sorted(check.get("env", {}).items())
    ]
    return "\n".join([*exports, command.strip()])


def _matrix_rows(outputs: dict[str, Any]) -> list[dict[str, Any]]:
    return [
        row
        for value in outputs.values()
        if isinstance(value, dict) and isinstance(value.get("include"), list)
        for row in value["include"]
    ]


def render_runner_summary(
    checks: list[dict[str, Any]], context: PlanContext, outputs: dict[str, Any]
) -> str:
    rows = _matrix_rows(outputs)
    self_hosted_rows = [row for row in rows if "self-hosted" in row["runs_on"]]
    lines = [
        "### Runner allocation",
        "",
        f"- Event: `{context.event_name}` (`{context.repository}`, head `{context.head_repository or context.repository}`)",
        f"- Self-hosted checks selected: {len(self_hosted_rows)}",
        f"- GitHub-hosted checks selected: {len(rows) - len(self_hosted_rows)}",
    ]
    for row in self_hosted_rows:
        lines.append(f"- `{row['id']}`: `{', '.join(row['runs_on'])}`")
    excluded = [
        (check["id"], reason)
        for check in checks
        if not check.get("nightly_only", False) or context.include_nightly
        if (reason := _unavailability_reason(check, context))
    ]
    if excluded:
        lines.extend(("", "Ineligible checks before impact filtering:", ""))
        lines.extend(f"- `{check_id}`: {reason}" for check_id, reason in excluded)
    return "\n".join(lines) + "\n\n"


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Plan TGOSKits CI matrices")
    parser.add_argument(
        "--mode",
        choices=("main", "starry-apps", "axvisor-nightly", "benchmarks"),
        required=True,
    )
    parser.add_argument("--repository", required=True)
    parser.add_argument("--repository-owner", required=True)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--head-repository", default="")
    parser.add_argument("--base-ref", default="")
    parser.add_argument("--git-ref", default=os.environ.get("GITHUB_REF", ""))
    parser.add_argument("--since-ref", default="")
    parser.add_argument("--boolean-input", action="append", default=[])
    parser.add_argument("--apps", default="", help="Comma-separated Starry app names (manual starry-apps mode only)")
    parser.add_argument("--arches", default="", help="Comma-separated architectures (manual starry-apps mode only)")
    parser.add_argument(
        "--output-file",
        type=Path,
        default=(
            Path(os.environ["GITHUB_OUTPUT"]) if "GITHUB_OUTPUT" in os.environ else None
        ),
    )
    parser.add_argument(
        "--summary-file",
        type=Path,
        default=(
            Path(os.environ["GITHUB_STEP_SUMMARY"])
            if "GITHUB_STEP_SUMMARY" in os.environ
            else None
        ),
    )
    args = parser.parse_args()
    if args.mode != "starry-apps" and (args.apps or args.arches):
        parser.error("--apps and --arches require --mode starry-apps")
    return args


def _selection_names(raw: str) -> tuple[str, ...]:
    names = tuple(dict.fromkeys(name.strip() for name in raw.split(",") if name.strip()))
    if raw.strip() and not names:
        raise PlanError("A non-empty selection must contain a name")
    return names


def main() -> int:
    args = _parse_args()
    impact = None
    context = PlanContext(
        repository=args.repository,
        repository_owner=args.repository_owner,
        event_name=args.event_name,
        head_repository=args.head_repository,
        base_ref=args.base_ref,
        git_ref=args.git_ref,
        enabled_boolean_inputs=frozenset(args.boolean_input),
        impact=impact,
    )
    try:
        if args.mode == "main":
            workspace_packages = _workspace_package_roots()
            checks = load_catalog(
                MAIN_PLAN_MANIFESTS, workspace_packages=workspace_packages
            )
            if context.uses_change_verification:
                ci_package_roots = {
                    workspace_packages[name]
                    for check in checks
                    for name in check.get("impact_packages", ())
                }
                context = replace(
                    context,
                    impact=analyze_pull_request(
                        WORKSPACE_ROOT, args.since_ref,
                        ci_package_roots=tuple(sorted(ci_package_roots)),
                    ),
                )
            context = _resolve_input_fallbacks(checks, context)
            impact = context.impact
            outputs = _build_main_plan(checks, context)
        elif args.mode == "benchmarks":
            outputs = build_benchmarks_plan(context)
        elif args.mode == "axvisor-nightly":
            outputs = build_axvisor_nightly_plan(context)
        else:
            outputs = build_starry_apps_plan(context, _selection_names(args.apps), _selection_names(args.arches))
    except (ImpactError, OSError, PlanError, tomllib.TOMLDecodeError) as error:
        print(f"CI planning failed: {error}", file=sys.stderr)
        return 1

    if args.output_file is not None:
        if args.mode == "main":
            outputs["workspace_packages"] = {
                name: path.as_posix() for name, path in workspace_packages.items()
            }
        else:
            outputs["container_images"] = matrix_images(_matrix_rows(outputs), ())
        write_github_outputs(outputs, args.output_file)
    else:
        print(json.dumps(outputs, indent=2))

    for name, value in outputs.items():
        if isinstance(value, dict) and isinstance(value.get("include"), list):
            print(f"{name}: {len(value['include'])} checks", file=sys.stderr)
    summaries = []
    if impact is not None:
        rows = _matrix_rows(outputs)
        selected_ids = [row["id"] for row in rows]
        selected_template_ids = {
            row.get("template_id", row["id"]) for row in rows
        }
        eligible_ids = [
            check["id"]
            for check in checks
            if _is_enabled(check, context)
        ]
        skipped_ids = [
            check_id
            for check_id in eligible_ids
            if check_id not in selected_template_ids
        ]
        summaries.append(render_summary(impact, selected_ids, skipped_ids))
    if args.mode == "main":
        summaries.append(render_runner_summary(checks, context, outputs))
    if summaries:
        summary = "\n".join(summaries)
        print(summary, file=sys.stderr)
        if args.summary_file is not None:
            with args.summary_file.open("a", encoding="utf-8") as summary_file:
                summary_file.write(summary)
    return 0


if __name__ == "__main__":
    sys.exit(main())
