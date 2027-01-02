#!/usr/bin/env python3
"""CI registrations for system groups and independently scheduled workloads."""

import os
import re
import tomllib
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from ci_impact import ARCH_TARGETS
from ci_suite_paths import SYSTEM_SUITE_ROOTS, system_suite_os

SYSTEM_SUITE_KINDS = frozenset(
    f"{os_name}-{platform}"
    for os_name in SYSTEM_SUITE_ROOTS
    for platform in ("qemu", "board")
)
SYSTEM_SUITE_FIELDS = {"kind", "arch", "board", "resource", "tier"}
KTEST_QEMU_KIND = "ktest-qemu"
KTEST_BOARD_KIND = "ktest-board"
KTEST_SUITE_KINDS = {KTEST_QEMU_KIND, KTEST_BOARD_KIND}
ARCEOS_BENCHMARK_KIND = "arceos-benchmark-qemu"
STARRY_APP_SUITE_KINDS = {"starry-app-qemu", "starry-app-board"}
ARCEOS_APP_SUITE_KINDS = {"arceos-app-board"}
AXVISOR_APP_QEMU_KIND = "axvisor-app-qemu"
APP_SUITE_KINDS = (
    STARRY_APP_SUITE_KINDS
    | ARCEOS_APP_SUITE_KINDS
    | {ARCEOS_BENCHMARK_KIND, AXVISOR_APP_QEMU_KIND}
)
SUPPORTED_SUITE_KINDS = SYSTEM_SUITE_KINDS | KTEST_SUITE_KINDS | APP_SUITE_KINDS
SUITE_FIELDS = {"kind", "arch", "board", "cases"}
KTEST_SUITE_FIELDS = SUITE_FIELDS | {
    "package", "test", "config", "qemu_config", "board_config"
}
ARCEOS_BENCHMARK_ROOT = Path("tests/benchmarks/arceos")
AXVISOR_BENCHMARK_ROOT = Path("tests/benchmarks/axvisor")
AXVISOR_APP_SUITE_ROOT = Path("apps/axvisor")
STARRY_APP_SUITE_ROOT = Path("tests/benchmarks/starry")
BENCHMARK_CASE_ROOTS = {ARCEOS_BENCHMARK_KIND: ARCEOS_BENCHMARK_ROOT}
IGNORED_MANIFEST_DIRS = frozenset({".git", "node_modules", "target"})


class SuiteRouteError(ValueError):
    """Raised when a changed test suite cannot map to one registered CI row."""


@dataclass(frozen=True)
class SuiteSelection:
    template_id: str
    row_id: str
    leaf_name: str
    command: str
    source_path: str


def resolve_suite_selections(
    workspace_root: Path,
    checks: Sequence[dict[str, Any]],
    changed_paths: Iterable[str],
) -> list[SuiteSelection]:
    """Resolve independently scheduled app/benchmark inputs, not system cases."""
    registrations = [
        (check, suite)
        for check in checks
        for suite in check.get("suite", ())
        if not is_system_suite(check, suite)
    ]
    selections: dict[tuple[str, str, str], SuiteSelection] = {}
    order = {check["id"]: index for index, check in enumerate(checks)}
    for path in sorted({Path(value) for value in changed_paths}):
        if system_suite_os(path) is not None:
            continue
        path_selections = _selections_for_path(registrations, path)
        if not path_selections and not _is_manual_app_path(workspace_root, path):
            raise SuiteRouteError(f"test suite path `{path}` is not registered in CI")
        for selection in path_selections:
            key = (selection.template_id, selection.leaf_name, selection.command)
            selections.setdefault(key, selection)
    return sorted(
        selections.values(),
        key=lambda selection: (
            order[selection.template_id], selection.leaf_name, selection.command
        ),
    )


def _selections_for_path(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    if path.is_relative_to(ARCEOS_BENCHMARK_ROOT):
        return _arceos_app_selections(registrations, path) + _benchmark_case_selections(
            registrations, path
        )
    return _ktest_selections(registrations, path) + _app_case_selections(registrations, path)


def _app_case_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    selections = []
    for check, suite in registrations:
        extra_inputs = (
            tuple(Path(value) for value in check.get("impact_paths", ()))
            if suite["kind"] == AXVISOR_APP_QEMU_KIND else ()
        )
        for case, root in zip(suite.get("cases", ()), _app_case_roots(suite)):
            if any(
                path.is_relative_to(candidate) or candidate.is_relative_to(path)
                for candidate in (root, *extra_inputs)
            ):
                selections.append(SuiteSelection(
                    template_id=check["id"],
                    row_id=_slugify(f"suite-{check['id']}-{case}"),
                    leaf_name=f"{_platform_label(check)} · {case}",
                    command=check["command"].strip(),
                    source_path=path.as_posix(),
                ))
    return selections


def _app_case_roots(suite: dict[str, Any]) -> list[Path]:
    kind = suite["kind"]
    if kind in STARRY_APP_SUITE_KINDS:
        root = STARRY_APP_SUITE_ROOT
    elif kind == AXVISOR_APP_QEMU_KIND:
        root = AXVISOR_APP_SUITE_ROOT / "normal"
    elif kind == "axvisor-board":
        # The existing IVSHMEM benchmark registration is not a system suite.
        root = AXVISOR_BENCHMARK_ROOT
    else:
        return []
    return [root / case for case in suite.get("cases", ())]


def _arceos_app_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    """Route a `tests/benchmarks/arceos` change to the benchmark check owning its deepest case.

    An ArceOS app benchmark declares the application paths it runs from
    relative to `tests/benchmarks/arceos`. The deepest declared case wins, so a
    mode-specific board or build configuration selects only the check that
    loads it while the shared application directory selects every mode. The
    owning check contributes its own command unchanged, and every file of one
    check produces the same row instead of one row per declared path.
    """
    matches: dict[str, tuple[int, dict[str, Any]]] = {}
    for check, registration in registrations:
        if registration["kind"] not in ARCEOS_APP_SUITE_KINDS:
            continue
        depths = [
            len(Path(case).parts)
            for case in registration.get("cases", ())
            if _is_prefix(path, ARCEOS_BENCHMARK_ROOT / case)
        ]
        if not depths:
            continue
        depth = max(depths)
        existing = matches.get(check["id"])
        if existing is None or depth > existing[0]:
            matches[check["id"]] = (depth, check)
    if not matches:
        return []
    deepest = max(depth for depth, _ in matches.values())
    return [
        SuiteSelection(
            template_id=check["id"],
            row_id=check["id"],
            leaf_name=check["name"],
            command=check["command"].strip(),
            source_path=path.as_posix(),
        )
        for depth, check in matches.values()
        if depth == deepest
    ]


def _benchmark_case_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    """Route a benchmark case change to its registered nightly command."""
    selections = []
    for check, registration in registrations:
        root = BENCHMARK_CASE_ROOTS.get(registration["kind"])
        if root is None:
            continue
        for case in registration.get("cases", ()):
            if not _is_prefix(path, root / case):
                continue
            selections.append(
                SuiteSelection(
                    template_id=check["id"],
                    row_id=_slugify(f"suite-{check['id']}-{case}"),
                    leaf_name=f"benchmark/{case}",
                    command=check["command"].strip(),
                    source_path=path.as_posix(),
                )
            )
    return selections


def _ktest_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    """Route a changed path to the ktest execution unit that owns it.

    A registration owns its declared config files and the directories holding
    them, which is where the generated guest resources, the board run config and
    the adjacent `guest-builds.toml` live. This branch runs before the runtime
    discovery, so a migrated case that still keeps its `board-*.toml` layout is
    routed here instead of being reported as a legacy `*-board` case. The routed
    run reuses the owning check's command, so an incremental pull request
    executes exactly the job CI already runs.
    """
    selections = []
    for check, registration in registrations:
        if registration["kind"] not in KTEST_SUITE_KINDS:
            continue
        declared = _ktest_declared_paths(registration)
        # A build profile can share its host and guest code with other profiles.
        roots = [config.parent for config in declared]
        roots.extend(Path(case) for case in registration.get("cases", ()))
        if not any(_is_prefix(path, root) for root in roots):
            continue
        test = registration["test"]
        selections.append(
            SuiteSelection(
                template_id=check["id"],
                row_id=_slugify(f"suite-{check['id']}-{test}"),
                leaf_name=f"{_platform_label(check)} · {test}",
                command=check["command"].strip(),
                source_path=path.as_posix(),
            )
        )
    return selections


def _is_manual_app_path(workspace_root: Path, path: Path) -> bool:
    if ARCEOS_BENCHMARK_ROOT in path.parents:
        root, min_depth = ARCEOS_BENCHMARK_ROOT, 1
    elif AXVISOR_APP_SUITE_ROOT in path.parents:
        root, min_depth = AXVISOR_APP_SUITE_ROOT, 2
    else:
        return False
    for parent in path.parents:
        if len(parent.relative_to(root).parts) < min_depth:
            break
        marker = workspace_root / parent / "ci.toml"
        if marker.is_file():
            if _toml_document(marker) != {"mode": "manual"}:
                raise SuiteRouteError(
                    f"`{marker.relative_to(workspace_root)}` must declare only mode = \"manual\""
                )
            return True
    return False


def validate_suite_catalog(
    workspace_root: Path,
    checks: Sequence[dict[str, Any]],
) -> None:
    """Check fixed app/benchmark declarations; xtask validates system ownership."""
    registrations = _suite_registrations(checks)
    _validate_arceos_app_registrations(workspace_root, registrations)
    for check, registration in registrations:
        kind = registration["kind"]
        if is_system_suite(check, registration) or kind in ARCEOS_APP_SUITE_KINDS:
            continue
        if kind in KTEST_SUITE_KINDS:
            _validate_ktest_registration(workspace_root, check, registration)
        elif kind == ARCEOS_BENCHMARK_KIND:
            _validate_benchmark_case_registration(workspace_root, check, registration)
        else:
            _validate_app_case_paths(workspace_root, check, registration)


def _validate_app_case_paths(
    workspace_root: Path,
    check: dict[str, Any],
    registration: dict[str, Any],
) -> None:
    kind = registration["kind"]
    roots = _app_case_roots(registration)
    if not roots:
        raise SuiteRouteError(f"check '{check['id']}' {kind} must declare cases")
    for case, path in zip(registration["cases"], roots, strict=True):
        relative = Path(case)
        if relative.is_absolute() or ".." in relative.parts or not relative.parts:
            raise SuiteRouteError(f"check '{check['id']}' has invalid case `{case}`")
        if not (workspace_root / path).is_dir():
            raise SuiteRouteError(f"check '{check['id']}' registers missing case `{path}`")


def _suite_registrations(
    checks: Sequence[dict[str, Any]],
) -> list[tuple[dict[str, Any], dict[str, Any]]]:
    return [
        (check, registration)
        for check in checks
        for registration in check.get("suite", ())
    ]


def _validate_arceos_app_registrations(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
) -> None:
    """Validate the application paths an ArceOS board benchmark declares.

    Every declared case must be a normalized relative path that already exists
    under `tests/benchmarks/arceos`: the registration names the paths the check runs from,
    it does not promise a layout the repository does not have. An ArceOS app
    benchmark owns its case directory together with the board and build
    configurations it loads, so a case may be a directory or a single file.
    """
    for check, registration in registrations:
        if registration["kind"] not in ARCEOS_APP_SUITE_KINDS:
            continue
        cases = registration.get("cases")
        if not cases:
            raise SuiteRouteError(
                f"check '{check['id']}' arceos app registration must declare cases"
            )
        for case in cases:
            relative = Path(case)
            if (
                "\\" in case
                or relative.is_absolute()
                or relative.as_posix() != case
                or not relative.parts
                or ".." in relative.parts
            ):
                raise SuiteRouteError(
                    f"check '{check['id']}' arceos app case `{case}` must be a "
                    "normalized relative path"
                )
            if not (workspace_root / ARCEOS_BENCHMARK_ROOT / relative).exists():
                raise SuiteRouteError(
                    f"check '{check['id']}' registers missing arceos app case "
                    f"`{case}` under {ARCEOS_BENCHMARK_ROOT}"
                )


def _validate_benchmark_case_registration(
    workspace_root: Path,
    check: dict[str, Any],
    registration: dict[str, Any],
) -> None:
    kind = registration["kind"]
    root = BENCHMARK_CASE_ROOTS[kind]
    cases = registration.get("cases")
    if not cases:
        raise SuiteRouteError(f"check '{check['id']}' {kind} must declare cases")
    for case in cases:
        path = Path(case)
        if path.is_absolute() or ".." in path.parts or not path.parts:
            raise SuiteRouteError(f"check '{check['id']}' has invalid case `{case}`")
        directory = root / path
        if not (workspace_root / directory).is_dir():
            raise SuiteRouteError(
                f"check '{check['id']}' registers missing {kind} case `{case}` under {root}"
            )
        if kind == ARCEOS_BENCHMARK_KIND:
            script = directory / "benchmark.sh"
            if not (workspace_root / script).is_file():
                raise SuiteRouteError(f"check '{check['id']}' requires `{script}`")
            expected = f"cargo xtask benchmark --os arceos --test {case}"
            if check["command"].strip() != expected:
                raise SuiteRouteError(
                    f"check '{check['id']}' must run the canonical benchmark command `{expected}`"
                )
            _validate_qemu_target(
                workspace_root, check, registration, directory / "arceos-build.toml"
            )


def _validate_ktest_registration(
    workspace_root: Path,
    check: dict[str, Any],
    registration: dict[str, Any],
) -> None:
    """Validate one ktest execution unit against the framework contract.

    `cargo xtask ktest` only accepts a workspace package that declares a
    `harness = false` `[[test]]` target of the given name together with explicit
    config files, so the catalog checks those facts instead of trusting the
    registration.
    """
    kind = registration["kind"]
    package = _require_ktest_string(check, registration, "package")
    test = _require_ktest_string(check, registration, "test")
    manifest = _package_manifest(workspace_root, package)
    if manifest is None:
        raise SuiteRouteError(
            f"check '{check['id']}' registers unknown workspace package `{package}`"
        )
    if not _declares_harness_false_test(manifest, test):
        raise SuiteRouteError(
            f"check '{check['id']}' registers ktest target `{test}`, but "
            f"{manifest.relative_to(workspace_root).as_posix()} declares no "
            f"harness=false [[test]] target with that name"
        )
    for case in registration.get("cases", ()):
        root = Path(case)
        if (
            root.is_absolute()
            or not root.parts
            or ".." in root.parts
            or root.as_posix() != case
            or not (workspace_root / root).is_dir()
            or not any(root in config.parents for config in _ktest_declared_paths(registration))
        ):
            raise SuiteRouteError(
                f"check '{check['id']}' ktest case `{case}` must contain a declared config"
            )
    for field in _ktest_config_fields(kind):
        rendered = _require_ktest_string(check, registration, field)
        if not (workspace_root / rendered).is_file():
            raise SuiteRouteError(
                f"check '{check['id']}' registers missing ktest {field} `{rendered}`"
            )
    if kind == KTEST_QEMU_KIND:
        _validate_qemu_target(
            workspace_root, check, registration, Path(registration["config"])
        )


def _ktest_declared_paths(registration: dict[str, Any]) -> tuple[Path, ...]:
    return tuple(
        Path(value)
        for value in (
            registration.get(field)
            for field in _ktest_config_fields(registration["kind"])
        )
        if isinstance(value, str) and value
    )


def _ktest_config_fields(kind: str) -> tuple[str, ...]:
    """Config files one ktest execution unit declares besides package and test."""
    if kind == KTEST_QEMU_KIND:
        return ("config", "qemu_config")
    return ("config", "board_config")


def _require_ktest_string(
    check: dict[str, Any],
    registration: dict[str, Any],
    field: str,
) -> str:
    value = registration.get(field)
    if not isinstance(value, str) or not value:
        raise SuiteRouteError(
            f"check '{check['id']}' {registration['kind']} registration must "
            f"declare a non-empty `{field}`"
        )
    return value


def _package_manifest(workspace_root: Path, package: str) -> Path | None:
    """Find the workspace manifest that declares `package`."""
    for manifest in _workspace_manifests(workspace_root):
        table = _toml_document(manifest).get("package")
        if isinstance(table, dict) and table.get("name") == package:
            return manifest
    return None


def _workspace_manifests(workspace_root: Path) -> list[Path]:
    """Every `Cargo.toml` in the workspace, skipping build and vendor trees."""
    manifests = []
    for directory, subdirectories, files in os.walk(workspace_root):
        subdirectories[:] = sorted(
            name for name in subdirectories if name not in IGNORED_MANIFEST_DIRS
        )
        if "Cargo.toml" in files:
            manifests.append(Path(directory) / "Cargo.toml")
    return manifests


def _declares_harness_false_test(manifest: Path, test: str) -> bool:
    """Report whether `manifest` declares `test` as a `harness = false` target."""
    entries = _toml_document(manifest).get("test")
    if not isinstance(entries, list):
        return False
    return any(
        isinstance(entry, dict)
        and entry.get("name") == test
        and entry.get("harness") is False
        for entry in entries
    )


def _validate_qemu_target(
    workspace_root: Path,
    check: dict[str, Any],
    registration: dict[str, Any],
    config: Path,
) -> None:
    """Require the qemu registration arch to match its build config target."""
    target = _toml_document(workspace_root / config).get("target")
    expected = ARCH_TARGETS.get(registration.get("arch"))
    if target != expected:
        raise SuiteRouteError(
            f"check '{check['id']}' registers arch `{registration.get('arch')}` "
            f"but {config} builds target `{target}`"
        )


def check_matches_input(check: dict[str, Any], selection: str) -> bool:
    os_name, separator, remainder = selection.partition(":")
    if not separator:
        return False
    registrations = check.get("suite", ())
    if remainder == "all":
        return any(
            _kind_os(registration["kind"]) == os_name
            and is_system_suite(check, registration)
            for registration in registrations
        )

    platform, separator, value = remainder.partition(":")
    if not separator:
        return False
    for registration in registrations:
        kind = registration["kind"]
        if not is_system_suite(check, registration) or _kind_os(kind) != os_name:
            continue
        if (
            platform == "qemu"
            and kind.endswith("-qemu")
            and registration.get("arch") == value
        ):
            return True
        if platform == "board" and kind.endswith("-board"):
            board = registration.get("board", "")
            if (
                board == value
                or board.startswith(f"{value}-")
                or value.startswith(f"{board}-")
            ):
                return True
    return False


def is_system_suite(check: dict[str, Any], suite: dict[str, Any]) -> bool:
    kind = suite["kind"]
    return kind in SYSTEM_SUITE_KINDS and not (
        kind == "axvisor-board" and check.get("phase") == "benchmark"
    )


def _kind_os(kind: str) -> str:
    return kind.split("-", maxsplit=1)[0]


def _platform_label(template: dict[str, Any]) -> str:
    return template["name"].split(" · ", maxsplit=1)[0]


def _toml_document(path: Path) -> dict[str, Any]:
    try:
        return tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise SuiteRouteError(f"cannot read {path.as_posix()}: {error}") from error


def _slugify(value: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", value.casefold()).strip("-")


def _is_prefix(path: Path, prefix: Path) -> bool:
    return path == prefix or prefix in path.parents
