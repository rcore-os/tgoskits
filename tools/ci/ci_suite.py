#!/usr/bin/env python3

import os
import re
import tomllib
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

from ci_impact import ARCH_TARGETS
from ci_suite_paths import (
    ARCEOS_BOARD_ROOT,
    ARCEOS_COMMON_ROOT,
    ARCEOS_QEMU_ROOT,
    AXVISOR_PROFILES,
    AXVISOR_ROOT,
    MANUAL_SYSTEM_PATHS,
    SYSTEM_SUITE_ROOTS as SUITE_ROOTS,
    relocated_system_path,
)

KTEST_QEMU_KIND = "ktest-qemu"
KTEST_BOARD_KIND = "ktest-board"
KTEST_SUITE_KINDS = frozenset({KTEST_QEMU_KIND, KTEST_BOARD_KIND})
# Script-driven ArceOS QEMU benchmarks name their owning directory and use the
# canonical benchmark entry instead of running through runtime test discovery.
ARCEOS_BENCHMARK_KIND = "arceos-benchmark-qemu"
ARCEOS_BENCHMARK_ROOT = Path("tests/benchmarks/arceos")
BENCHMARK_CASE_ROOTS = {ARCEOS_BENCHMARK_KIND: ARCEOS_BENCHMARK_ROOT}
# Manifest directories that never declare a workspace package.
IGNORED_MANIFEST_DIRS = frozenset({".git", "node_modules", "target"})
SUPPORTED_SUITE_KINDS = {
    "arceos-qemu",
    "arceos-board",
    "starry-qemu",
    "starry-board",
    "starry-app-qemu",
    "starry-app-board",
    "arceos-app-board",
    ARCEOS_BENCHMARK_KIND,
    "axvisor-qemu",
    "axvisor-board",
    KTEST_QEMU_KIND,
    KTEST_BOARD_KIND,
}
# The ktest fields describe one `cargo xtask ktest` execution unit: the package
# and `harness = false` test target plus the config files the runner consumes.
SUITE_FIELDS = {
    "kind",
    "arch",
    "board",
    "cases",
    "group",
    "package",
    "test",
    "config",
    "qemu_config",
    "board_config",
}
ARCEOS_GENERIC_QEMU_GROUPS = {"boot", "cpu", "drivers"}
ARCEOS_CPU_QEMU = ARCEOS_QEMU_ROOT / "cpu"
ARCEOS_CPU_QEMU_CATALOG = ARCEOS_CPU_QEMU / "normal/suite.toml"
ARCEOS_CPU_COMMON = ARCEOS_COMMON_ROOT / "cpu"
ARCEOS_RUST_COMMON = ARCEOS_COMMON_ROOT / "rust"
AXVISOR_APP_SUITE_ROOT = Path("apps/axvisor")
EXTRA_SUITE_ROOTS = {
    # AxVisor nightly cases were migrated out of `tests/system/axvisor` into
    # `apps/axvisor`; both trees (plus the benchmark tree) are registered
    # AxVisor suites and must be discovered together.
    "axvisor": (Path("tests/benchmarks/axvisor"), AXVISOR_APP_SUITE_ROOT),
}
# Starry board/QEMU nightly measurements live under `tests/benchmarks/starry` and are
# selected through `cargo xtask benchmark ...`, so they need their own suite
# kind instead of the `starry test` runtime discovery.
STARRY_APP_SUITE_ROOT = Path("tests/benchmarks/starry")
STARRY_APP_SUITE_KINDS = frozenset({"starry-app-qemu", "starry-app-board"})
# ArceOS board benchmarks are applications under `tests/benchmarks/arceos` that run through
# their own script together with the board and build configurations they load.
# They are not `tests/system/arceos` runtime cases, so they need an app suite kind
# of their own. Unlike a Starry benchmark case, which is one directory, an
# ArceOS app registration owns every application path its check runs from.
ARCEOS_APP_SUITE_KINDS = frozenset({"arceos-app-board"})
# App suite kinds own the paths they declare instead of a runtime case
# capability, so an OS input selection never claims them.
APP_SUITE_KINDS = (
    STARRY_APP_SUITE_KINDS
    | ARCEOS_APP_SUITE_KINDS
    | frozenset(BENCHMARK_CASE_ROOTS)
)


def _starry_case_id(path: str) -> str:
    """Keep CLI selectors stable when source wrappers move."""
    for directory, selector in (
        ("qemu/standard", "qemu"),
        ("qemu/x86_64/ahci-single", "ahci-single"),
        ("qemu/x86_64/timer-preemption", "timer-preemption-x86"),
        ("qemu/x86_64/e1000", "qemu-e1000"),
    ):
        if path == directory:
            return selector
        if path.startswith(directory + "/"):
            return selector + path[len(directory):]
    return path


def _starry_board_case_id(path: str) -> str:
    return "board-" + path.removeprefix("board/") if path.startswith("board/") else path


def _relocated_starry_path(root: Path, path: Path) -> Path:
    """Route removed source paths in a migration diff to their current owner."""
    if path.exists() or not _is_prefix(path, root):
        return path
    relative = path.relative_to(root)
    parts = relative.parts
    if parts[:2] == ("qemu", "exclusive-affinity"):
        return root / "qemu/standard/pid1/qemu-aarch64.toml"
    # Removed ARM boot configurations are now owned by the OpenRC composite.
    for prefix in (("qemu", "gicv2-boot"), ("qemu", "standard", "gicv2-boot")):
        if parts[:len(prefix)] == prefix:
            return root.joinpath("qemu/standard/openrc", *parts[len(prefix):])
    if parts[:2] in {("qemu", "standard"), ("qemu", "x86_64")}:
        return path
    system = root / "qemu/standard/system"
    if len(parts) >= 3 and parts[:2] == ("qemu", "system") and system.is_dir():
        project = parts[2]
        for category in system.iterdir():
            candidate = category / project
            if (candidate / "CMakeLists.txt").is_file():
                return candidate.joinpath(*parts[3:])
        if project == "common":
            return root / "common"
    if parts[:2] == ("board-common", "network-test"):
        return root.joinpath("common/network", *parts[2:])
    if len(parts) >= 2 and parts[:2] == ("qemu", "tty-console-input-burst"):
        return root.joinpath("qemu/standard/openrc", *parts[2:])
    if parts and parts[0] == "qemu" and (root / "qemu/standard").is_dir():
        return root.joinpath("qemu/standard", *parts[1:])
    for directory, destination in (
        ("ahci-single", "qemu/x86_64/ahci-single"),
        ("timer-preemption-x86", "qemu/x86_64/timer-preemption"),
        ("qemu-e1000", "qemu/x86_64/e1000"),
    ):
        if parts and parts[0] == directory:
            return root.joinpath(destination, *parts[1:])
    if parts and parts[0].startswith("board-"):
        return root.joinpath("board", parts[0].removeprefix("board-"), *parts[1:])
    return path


class SuiteRouteError(ValueError):
    """Raised when a changed test suite cannot map to one registered CI row."""


@dataclass(frozen=True)
class SuiteSelection:
    template_id: str
    row_id: str
    leaf_name: str
    command: str
    source_path: str
    batch_key: tuple[str, str | None, Path] | None = None
    batch_cases: tuple[str, ...] = ()
    batch_command: str | None = None


@dataclass(frozen=True)
class _RuntimeCase:
    kind: str
    arch: str | None
    board: str | None
    case: str
    case_dir: Path
    wrapper_dir: Path
    runtime_config: Path
    build_config: Path
    check: Path | None = None


def resolve_suite_selections(
    workspace_root: Path,
    checks: Sequence[dict[str, Any]],
    changed_paths: Iterable[str],
) -> list[SuiteSelection]:
    registrations = _suite_registrations(checks)
    selections: dict[tuple[str, str, str], SuiteSelection] = {}
    batches: dict[tuple[str, tuple[str, str | None, Path]], tuple[SuiteSelection, list[str]]] = {}
    check_order = {check["id"]: index for index, check in enumerate(checks)}

    # Git reports moves as a deletion and an addition. Route each owner
    # once, preferring the current path in diagnostics when both are present.
    current_paths: dict[Path, str] = {}
    for rendered_path in sorted(set(changed_paths)):
        path = Path(rendered_path)
        current = relocated_system_path(workspace_root, path)
        if path == current or current not in current_paths:
            current_paths[current] = rendered_path

    for path, rendered_path in sorted(current_paths.items()):
        if any(path.is_relative_to(manual) for manual in MANUAL_SYSTEM_PATHS):
            continue
        path_selections = _selections_for_path(
            workspace_root,
            registrations,
            path,
        )
        if not path_selections:
            if _is_manual_app_path(workspace_root, path):
                continue
            raise SuiteRouteError(
                f"test suite path `{rendered_path}` is not registered in CI"
            )
        for selection in path_selections:
            selection = replace(selection, source_path=rendered_path)
            if selection.batch_key is not None:
                key = (selection.template_id, selection.batch_key)
                if key not in batches:
                    batches[key] = (selection, list(selection.batch_cases))
                else:
                    _, cases = batches[key]
                    for case in selection.batch_cases:
                        if case not in cases:
                            cases.append(case)
                continue
            key = (selection.template_id, selection.leaf_name, selection.command)
            selections.setdefault(key, selection)

    for selection, cases in batches.values():
        case_list = ",".join(cases)
        platform, _, _ = selection.leaf_name.partition(" · ")
        assert selection.batch_command is not None
        command = selection.batch_command.format(cases=case_list)
        leaf_name = f"{platform} · {case_list}"
        row_id = _slugify(f"suite-{selection.template_id}-{case_list}")
        selections[(selection.template_id, leaf_name, command)] = SuiteSelection(
            template_id=selection.template_id,
            row_id=row_id,
            leaf_name=leaf_name,
            command=command,
            source_path=selection.source_path,
        )

    return sorted(
        selections.values(),
        key=lambda selection: (
            check_order[selection.template_id],
            selection.leaf_name,
            selection.command,
        ),
    )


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
    registrations = _suite_registrations(checks)
    _validate_starry_app_registrations(workspace_root, registrations)
    _validate_arceos_app_registrations(workspace_root, registrations)
    discovered = {
        "arceos": _discover_arceos_board_cases(workspace_root),
        "starry": _discover_runtime_cases(
            workspace_root / SUITE_ROOTS["starry"],
            "starry",
        ),
        "axvisor": _discover_os_runtime_cases(workspace_root, "axvisor"),
    }
    for check, registration in registrations:
        kind = registration["kind"]
        if kind in BENCHMARK_CASE_ROOTS:
            _validate_benchmark_case_registration(workspace_root, check, registration)
            continue
        if kind in APP_SUITE_KINDS:
            continue
        if kind in KTEST_SUITE_KINDS:
            _validate_ktest_registration(workspace_root, check, registration)
            continue
        if kind == "arceos-qemu":
            arch = registration["arch"]
            group = registration.get("group")
            if group in ARCEOS_GENERIC_QEMU_GROUPS:
                cases = _generic_arceos_runtime_cases(workspace_root, group)
                present = {case.case for case in cases if case.arch == arch}
                required = set(registration.get("cases", present))
                if not required or required - present:
                    raise SuiteRouteError(f"check '{check['id']}' registers missing {group} cases: {sorted(required - present)}")
                continue
            rust_root = workspace_root / ARCEOS_QEMU_ROOT / "rust"
            runtime = rust_root / f"qemu-{arch}.toml"
            build = rust_root / f"build-{ARCH_TARGETS[arch]}.toml"
            if runtime.is_file() and build.is_file():
                continue
            raise SuiteRouteError(
                f"check '{check['id']}' registers missing ArceOS QEMU capability {arch}"
            )

        candidates = [
            runtime_case
            for runtime_case in discovered[_kind_os(kind)]
            if runtime_case.kind == kind
            and (
                registration.get("arch") is None
                or runtime_case.arch == registration["arch"]
            )
            and (
                registration.get("board") is None
                or runtime_case.board == registration["board"]
            )
        ]
        registered_cases = registration.get("cases")
        if registered_cases:
            present = {runtime_case.case for runtime_case in candidates}
            present.update(
                runtime_case.case.rsplit("/", 1)[0]
                for runtime_case in candidates
                if runtime_case.check is not None
            )
            missing = set(registered_cases) - present
            if missing:
                raise SuiteRouteError(
                    f"check '{check['id']}' registers missing suite cases: {sorted(missing)}"
                )
        elif not candidates:
            raise SuiteRouteError(
                f"check '{check['id']}' registers a suite capability with no runtime cases"
            )

    for runtime_cases in discovered.values():
        for runtime_case in runtime_cases:
            _registered_template(
                registrations,
                kind=runtime_case.kind,
                arch=runtime_case.arch,
                board=runtime_case.board,
                case=runtime_case.case,
            )


def check_matches_input(check: dict[str, Any], selection: str) -> bool:
    os_name, separator, remainder = selection.partition(":")
    if not separator:
        return False
    registrations = check.get("suite", ())
    if remainder == "all":
        return any(
            _kind_os(registration["kind"]) == os_name
            and registration["kind"] not in APP_SUITE_KINDS
            for registration in registrations
        )

    platform, separator, value = remainder.partition(":")
    if not separator:
        return False
    for registration in registrations:
        kind = registration["kind"]
        if kind in APP_SUITE_KINDS or _kind_os(kind) != os_name:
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


def _generic_arceos_runtime_cases(workspace_root: Path, group: str) -> list[_RuntimeCase]:
    root = workspace_root / ARCEOS_QEMU_ROOT / group
    catalog = workspace_root / ARCEOS_CPU_QEMU_CATALOG
    if group == "cpu" and catalog.is_file():
        return _cpu_runtime_cases(catalog.parent, _toml_document(catalog))
    if group == "drivers" and (root / "suite.toml").is_file():
        return _driver_runtime_cases(root)
    return _discover_runtime_cases(root, "arceos")


def _driver_runtime_cases(root: Path) -> list[_RuntimeCase]:
    suite = _toml_document(root / "suite.toml")
    order, batches = suite.get("run_order", []), suite.get("batches", {})
    if (suite.get("schema_version") != 1 or not order or len(order) != len(set(order))
            or set(order) != set(batches)):
        raise SuiteRouteError("invalid drivers startup declaration")
    result, members = [], set()
    for name in order:
        batch = batches[name]
        if (not re.fullmatch(r"[A-Za-z0-9_-]+", name) or batch.get("arch") not in ARCH_TARGETS
                or not batch.get("tests")):
            raise SuiteRouteError("invalid driver batch")
        for field in ("build_config", "qemu_config"):
            path = Path(batch.get(field, ""))
            if not path.parts or path.is_absolute() or ".." in path.parts or not (root / path).is_file():
                raise SuiteRouteError("driver configuration missing or outside suite")
        for test in batch["tests"]:
            if (not re.fullmatch(r"[A-Za-z0-9_-]+", test.get("id", ""))
                    or test["id"] in members or test["id"] in batches
                    or not re.fullmatch(r"crate(?:::[A-Za-z0-9_]+)+", test.get("entry", ""))):
                raise SuiteRouteError("invalid or ambiguous driver member")
            members.add(test["id"])
        build, runtime = root / batch["build_config"], root / batch["qemu_config"]
        if not _toml_document(build).get("freestanding", False):
            raise SuiteRouteError("driver batch requires freestanding runtime")
        if any(test.get("pcm_waveform", False) for test in batch["tests"]) and not _toml_document(runtime).get("host_pcm_waveform"):
            raise SuiteRouteError("driver waveform member requires host verification")
        result.append(_RuntimeCase("arceos-qemu", batch["arch"], None, name, root, root, runtime, build))
    return result


def _cpu_runtime_cases(root: Path, catalog: dict[str, Any]) -> list[_RuntimeCase]:
    order, batches = catalog.get("run_order", []), catalog.get("batches", {})
    if (catalog.get("schema_version") != 1 or not order or len(order) != len(set(order))
            or set(order) != set(batches)):
        raise SuiteRouteError("invalid CPU batch declaration or startup order")
    result = []
    for name in order:
        batch = batches[name]
        if (not re.fullmatch(r"[A-Za-z0-9_-]+", name) or batch.get("arch") not in ARCH_TARGETS
                or batch.get("image") not in {"std", "freestanding"}
                or batch.get("mode") not in {"normal", "expected-fault"} or not batch.get("tests")):
            raise SuiteRouteError(f"CPU batch {name!r} has invalid identity, runtime or members")
        if batch["mode"] == "expected-fault" and len(batch["tests"]) != 1:
            raise SuiteRouteError(f"CPU diagnostic batch {name!r} must have one member")
        for field in ("build_config", "qemu_config"):
            relative = Path(batch[field])
            if relative.is_absolute() or ".." in relative.parts or not relative.parts:
                raise SuiteRouteError(f"CPU batch {name!r} configuration escapes its suite")
        build, runtime = root / batch["build_config"], root / batch["qemu_config"]
        if not build.is_file() or not runtime.is_file():
            raise SuiteRouteError(f"CPU batch {name!r} references missing configurations")
        result.append(_RuntimeCase("arceos-qemu", batch["arch"], None, name,
            runtime.parent, build.parent, runtime, build))
    return result


def _cpu_feature_closure(features: Sequence[str], graph: dict[str, Any]) -> set[str]:
    pending, result = list(features), set()
    while pending:
        feature = pending.pop()
        if feature in result:
            continue
        result.add(feature)
        pending.extend(item for item in graph.get(feature, []) if item in graph)
    return result


def _cpu_batch_features(batch: dict[str, Any]) -> set[str]:
    features = set(batch.get("features", []))
    for test in batch["tests"]:
        features.update(test.get("features", []))
    return {
        feature.removeprefix("cpu-tests/") for feature in features
        if feature.startswith("cpu-tests/")
    }


def _cpu_selections(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    qemu_only = path.is_relative_to(ARCEOS_CPU_QEMU)
    relative = path.relative_to(ARCEOS_CPU_QEMU if qemu_only else ARCEOS_CPU_COMMON)
    board_source = relative.parts[:2] == ("src", "board")
    board_name = relative.parts[2] if board_source and len(relative.parts) >= 4 else None
    shared_entry = relative.parts[:1] == ("normal",) and not qemu_only
    config = qemu_only and relative.is_relative_to("normal/configs")
    image = None
    if qemu_only and relative == Path("Cargo.toml"):
        image = "std"
    elif shared_entry and relative.is_relative_to("normal/freestanding"):
        image = "freestanding"
    elif qemu_only and relative.parts and not config and path != ARCEOS_CPU_QEMU_CATALOG:
        return []

    arch = next((stem for part in relative.parts if (stem := Path(part).stem) in ARCH_TARGETS), None)
    module = None
    # Source modules can be feature-gated (including transitive features).
    # Modules without their own feature are shared by the applicable consumers.
    if relative.parts[:1] == ("src",):
        graph = _toml_document(workspace_root / ARCEOS_CPU_COMMON / "Cargo.toml").get("features", {})
        module = next(
            (name for part in relative.parts[1:] if (name := Path(part).stem.replace("_", "-")) in graph),
            None,
        )
    else:
        graph = {}

    qemu_cases = []
    if not board_source:
        manifest = workspace_root / ARCEOS_CPU_QEMU_CATALOG
        catalog = _toml_document(manifest)
        for case in _cpu_runtime_cases(manifest.parent, catalog):
            batch = catalog["batches"][case.case]
            if (arch and case.arch != arch) or (image and batch["image"] != image):
                continue
            if config and not (workspace_root / path).is_relative_to(case.case_dir):
                continue
            if module and module not in _cpu_feature_closure(_cpu_batch_features(batch), graph):
                continue
            qemu_cases.append(case)

    board_cases = []
    if not qemu_only:
        for case, batch in _arceos_board_suite_batches(workspace_root):
            if (board_name and case.board != board_name) or (arch and batch["arch"] != arch):
                continue
            if image and batch["image"] != image:
                continue
            features = _cpu_batch_features(batch)
            if batch["executor"] != "cpu" and (shared_entry or not features):
                continue
            if module and module not in _cpu_feature_closure(features, graph):
                continue
            if board_source and not module and not any(
                test["entry"].startswith("cpu_tests::board::") for test in batch["tests"]
            ):
                continue
            board_cases.append(case)

    return (
        _runtime_selections(registrations, path, qemu_cases, suite_group="cpu")
        + _runtime_selections(registrations, path, board_cases)
    )


def _arceos_path_selections(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    if path == SUITE_ROOTS["arceos"]:
        return _arceos_all_selections(registrations, path)
    if path.is_relative_to(ARCEOS_BOARD_ROOT):
        board_path = path.relative_to(ARCEOS_BOARD_ROOT)
        if not board_path.parts:
            return []
        board_root = workspace_root / ARCEOS_BOARD_ROOT / board_path.parts[0]
        cases = [
            case for case in _discover_arceos_board_cases(workspace_root)
            if case.runtime_config.is_relative_to(board_root)
        ]
        matches = _matching_runtime_cases(cases, workspace_root / path, workspace_root)
        if not matches and (board_root / "suite.toml").is_file():
            matches = cases
        return _runtime_selections(registrations, path, matches)

    if path.is_relative_to(ARCEOS_COMMON_ROOT):
        relative = path.relative_to(ARCEOS_COMMON_ROOT)
        if relative.parts[:1] == ("rust",):
            return (
                _arceos_qemu_group_selections(registrations, path, "rust")
                + _rust_board_selections(workspace_root, registrations, path)
            )
        if relative.parts[:1] == ("cpu",):
            return _cpu_selections(workspace_root, registrations, path)
        if relative.parts[:1] == ("build-support",):
            # Both CPU images, the Rust harness and the driver harness compile
            # this build dependency. Only the declared boards use its bindings.
            selections = _arceos_qemu_group_selections(registrations, path, "rust")
            for group in ("cpu", "drivers"):
                cases = _generic_arceos_runtime_cases(workspace_root, group)
                selections.extend(_runtime_selections(registrations, path, cases, suite_group=group))
            cases = [case for case, _ in _arceos_board_suite_batches(workspace_root)]
            return selections + _runtime_selections(registrations, path, cases)
        return []

    if path.is_relative_to(ARCEOS_QEMU_ROOT):
        parts = path.relative_to(ARCEOS_QEMU_ROOT).parts
        if not parts:
            return []
        group, *relative = parts
        if group in {"rust", "c"}:
            return _arceos_qemu_group_selections(registrations, path, group, relative)
        if group == "cpu" and (workspace_root / ARCEOS_CPU_QEMU_CATALOG).is_file():
            return _cpu_selections(workspace_root, registrations, path)
        if group in ARCEOS_GENERIC_QEMU_GROUPS:
            cases = _generic_arceos_runtime_cases(workspace_root, group)
            matching = _matching_runtime_cases(cases, workspace_root / path, workspace_root)
            return _runtime_selections(registrations, path, matching, suite_group=group)
    return []


def _selections_for_path(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    ktest = _ktest_selections(registrations, path)
    if ktest:
        return ktest
    if _is_prefix(path, SUITE_ROOTS["arceos"]):
        return _arceos_path_selections(workspace_root, registrations, path)
    if _is_prefix(path, STARRY_APP_SUITE_ROOT):
        return _starry_app_selections(registrations, path)
    if any(_is_prefix(path, root) for root in BENCHMARK_CASE_ROOTS.values()):
        return _arceos_app_selections(registrations, path) + _benchmark_case_selections(
            registrations, path
        )
    for os_name in ("starry", "axvisor"):
        if any(_is_prefix(path, root) for root in _suite_roots(os_name)):
            return _discovered_selections(
                workspace_root,
                registrations,
                path,
                os_name,
            )
    return []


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


def _starry_app_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    """Route a `tests/benchmarks/starry` change to its registered nightly check.

    Starry benchmark cases run through `cargo xtask benchmark`, so the registration
    names the case directory relative to `tests/benchmarks/starry` and the owning
    check contributes its own command unchanged.
    """
    selections = []
    for check, registration in registrations:
        if registration["kind"] not in STARRY_APP_SUITE_KINDS:
            continue
        for case in registration.get("cases", ()):
            if not _is_prefix(path, STARRY_APP_SUITE_ROOT / case):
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


def _arceos_qemu_group_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
    group: str,
    relative: Sequence[str] = (),
) -> list[SuiteSelection]:
    case = None
    display_case = group
    if group == "rust" and len(relative) >= 2 and relative[0] == "cases":
        case = relative[1]
        display_case = f"rust/{case}"

    arches = _arches_for_path(path)
    if not arches:
        arches = {
            registration["arch"]
            for _, registration in registrations
            if registration["kind"] == "arceos-qemu" and registration.get("group") is None
        }

    selections = []
    for arch in sorted(arches, key=_arch_sort_key):
        template = _registered_template(
            registrations,
            kind="arceos-qemu",
            arch=arch,
            case=case,
        )
        if template is None:
            continue
        command = f"cargo xtask arceos test qemu --arch {arch} --test-group {group}"
        if case is not None:
            command += f" --test-case {case}"
        selections.append(
            _selection(
                template,
                f"QEMU {arch}",
                display_case,
                command,
                path,
            )
        )
    return selections


def _arceos_all_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    selections = []
    for check, registration in registrations:
        if registration["kind"] != "arceos-qemu":
            continue
        arch = registration["arch"]
        selections.append(
            _selection(
                check,
                f"QEMU {arch}",
                "all",
                check["command"],
                path,
            )
        )
    return selections


def _discovered_selections(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
    os_name: str,
) -> list[SuiteSelection]:
    absolute_path = workspace_root / path
    absolute_root = workspace_root / _owning_suite_root(path, os_name)
    cases = _discover_os_runtime_cases(workspace_root, os_name)

    if (
        os_name == "axvisor"
        and absolute_root != workspace_root / AXVISOR_ROOT
        and not absolute_path.exists()
    ):
        relative = absolute_path.relative_to(absolute_root)
        if relative.parts[:1] == ("normal",):
            absolute_path = absolute_root.joinpath(*relative.parts[1:])

    if os_name == "starry":
        absolute_path = _relocated_starry_path(absolute_root, absolute_path)
        if _is_prefix(absolute_path, absolute_root / "common"):
            shared_cases = cases
            if _is_prefix(absolute_path, absolute_root / "common/network"):
                shared_cases = [case for case in cases if case.kind == "starry-board"]
            return _runtime_selections(registrations, path, shared_cases)

    grouped = _starry_grouped_subcase(absolute_root, absolute_path, cases)
    if grouped is not None:
        matching_cases, selector = grouped
        selections = _runtime_selections(
            registrations,
            path,
            matching_cases,
            selector_override=selector,
        )
        if os_name == "starry":
            selections.extend(_runtime_selections(
                registrations, path,
                _starry_project_board_consumers(absolute_path, cases),
            ))
        return selections

    matching_cases = _matching_runtime_cases(cases, absolute_path, workspace_root)
    return _runtime_selections(registrations, path, matching_cases)


def _owning_suite_root(path: Path, os_name: str) -> Path:
    for root in _suite_roots(os_name):
        if _is_prefix(path, root):
            return root
    return SUITE_ROOTS[os_name]


def _suite_roots(os_name: str) -> tuple[Path, ...]:
    return (SUITE_ROOTS[os_name], *EXTRA_SUITE_ROOTS.get(os_name, ()))


def _discover_os_runtime_cases(
    workspace_root: Path,
    os_name: str,
) -> list[_RuntimeCase]:
    cases: list[_RuntimeCase] = []
    for root in _suite_roots(os_name):
        excluded = (workspace_root / AXVISOR_PROFILES,) if root == AXVISOR_ROOT else ()
        cases.extend(_discover_runtime_cases(workspace_root / root, os_name, excluded=excluded))
    return cases


def _axvisor_app_case(runtime_case: _RuntimeCase) -> bool:
    return runtime_case.kind.startswith("axvisor-") and any(
        parent.name == "axvisor" and parent.parent.name == "apps"
        for parent in runtime_case.runtime_config.parents
    )


def _runtime_selections(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
    cases: Sequence[_RuntimeCase],
    *,
    selector_override: str | None = None,
    suite_group: str | None = None,
) -> list[SuiteSelection]:
    selections = []
    board_batches: dict[
        tuple[str, str | None, Path], list[tuple[str, _RuntimeCase, dict[str, Any]]]
    ] = {}
    for runtime_case in cases:
        selector = selector_override or runtime_case.case
        app_case = _axvisor_app_case(runtime_case)
        entry = "app" if app_case else "test"
        selector_option = "--app" if app_case else "--test-case"
        template = _registered_template(
            registrations,
            kind=runtime_case.kind,
            arch=runtime_case.arch,
            board=runtime_case.board,
            case=runtime_case.case,
            group=suite_group,
        )
        if template is None:
            continue
        if template.get("benchmark", False) or template.get("phase") == "benchmark":
            # Benchmark manifest checks own one canonical command; emit it
            # directly instead of synthesizing a per-case or batched command.
            selections.append(
                _selection(
                    template,
                    _platform_label(template),
                    selector,
                    template["command"].strip(),
                    path,
                )
            )
            continue

        if runtime_case.kind in {"starry-board", "axvisor-board"}:
            key = (template["id"], runtime_case.board, runtime_case.build_config)
            board_batches.setdefault(key, []).append((selector, runtime_case, template))
            continue

        if runtime_case.kind == "arceos-qemu":
            platform = f"QEMU {runtime_case.arch}"
            command = (f"cargo xtask arceos test qemu --arch {runtime_case.arch} "
                f"--test-group {suite_group} --test-case {selector}")
        elif runtime_case.kind == "starry-qemu":
            platform = f"QEMU {runtime_case.arch}"
            command = (
                f"cargo xtask starry test qemu --arch {runtime_case.arch} "
                f"--test-case {selector}"
            )
        elif runtime_case.kind == "axvisor-qemu":
            variant = _case_variant(runtime_case.case)
            platform = (
                f"{variant.upper()} {runtime_case.arch}"
                if variant in {"vmx", "svm"}
                else f"QEMU {runtime_case.arch}"
            )
            command = (
                f"cargo xtask axvisor {entry} qemu --arch {runtime_case.arch} "
                f"{'--group normal ' if app_case else ''}{selector_option} {selector}"
            )
        else:
            platform = _platform_label(template)
            os_cli = _kind_os(runtime_case.kind)
            command = (
                f"cargo xtask {os_cli} test board --test-case {selector} "
                f"--board {runtime_case.board}"
            )

        if runtime_case.kind == "axvisor-qemu" and runtime_case.check is not None:
            selections.append(_selection(
                template, platform, selector, command, path,
                batch_key=(template["id"], runtime_case.arch, runtime_case.runtime_config),
                batch_cases=(selector,),
                batch_command=command.removesuffix(selector) + "{cases}",
            ))
        else:
            selections.append(_selection(template, platform, selector, command, path))

    for batch in board_batches.values():
        selectors = [selector for selector, _, _ in batch]
        runtime_case = batch[0][1]
        template = batch[0][2]
        selector_list = ",".join(selectors)
        platform = _platform_label(template)
        os_cli = _kind_os(runtime_case.kind)
        app_case = _axvisor_app_case(runtime_case)
        entry = "app" if app_case else "test"
        selector_option = "--app" if app_case else "--test-case"
        group_option = " --group normal" if app_case and runtime_case.kind == "axvisor-board" else ""
        command = (
            f"cargo xtask {os_cli} {entry} board{group_option} "
            f"{selector_option} {selector_list} --board {runtime_case.board}"
        )
        batch_command = (
            f"cargo xtask {os_cli} {entry} board{group_option} "
            f"{selector_option} {{cases}} --board {runtime_case.board}"
        )
        selections.append(
            _selection(
                template,
                platform,
                selector_list,
                command,
                path,
                batch_key=(template["id"], runtime_case.board, runtime_case.build_config),
                batch_cases=tuple(selectors),
                batch_command=batch_command,
            )
        )
    return selections


def _arceos_board_suite_batches(workspace_root: Path) -> list[tuple[_RuntimeCase, dict[str, Any]]]:
    result = []
    for path in sorted((workspace_root / ARCEOS_BOARD_ROOT).glob("*/suite.toml")):
        suite = _toml_document(path)
        order, batches = suite.get("run_order", []), suite.get("batches", {})
        if (suite.get("schema_version") != 1
                or not re.fullmatch(r"[A-Za-z0-9_-]+", suite.get("board", "")) or not order
                or len(order) != len(set(order)) or set(order) != set(batches)):
            raise SuiteRouteError(f"invalid board suite startup order: {path}")
        members, builds = set(), set()
        for name in order:
            batch = batches[name]
            if (not re.fullmatch(r"[A-Za-z0-9_-]+", name)
                    or batch.get("arch") not in ARCH_TARGETS or batch.get("image") not in {"std", "freestanding"}
                    or batch.get("executor") not in {"rust", "cpu"} or not batch.get("tests")
                    or (batch["executor"] == "rust" and batch["image"] != "std")):
                raise SuiteRouteError(f"invalid board batch {name!r}")
            for field in ("build_config", "board_config"):
                config = Path(batch.get(field, ""))
                if not config.parts or config.is_absolute() or ".." in config.parts or not (path.parent / config).is_file():
                    raise SuiteRouteError(f"invalid board batch configuration: {field}")
            if batch["build_config"] in builds:
                raise SuiteRouteError("board batches must own distinct build configurations")
            builds.add(batch["build_config"])
            build = _toml_document(path.parent / batch["build_config"])
            if (build.get("package") != batch.get("package")
                    or bool(build.get("freestanding", False)) != (batch["image"] == "freestanding")):
                raise SuiteRouteError("board build package or runtime disagrees with its batch")
            for test in batch["tests"]:
                if (not re.fullmatch(r"[A-Za-z0-9_-]+", test.get("id", "")) or test["id"] in members
                        or not re.fullmatch(r"(?:crate|cpu_tests)(?:::[A-Za-z0-9_]+)+", test.get("entry", ""))
                        or test.get("returns") not in {"unit", "result"}
                        or not isinstance(test.get("features"), list)
                        or (batch["executor"] == "cpu" and (test["returns"] != "unit"
                            or not test["entry"].startswith("cpu_tests::")))):
                    raise SuiteRouteError("invalid or duplicate board member")
                if test["id"] in batches and not (test["id"] == name and len(batch["tests"]) == 1):
                    raise SuiteRouteError("ambiguous board batch/member selector")
                members.add(test["id"])
            for feature in batch.get("features", []) + [feature for test in batch["tests"] for feature in test["features"]]:
                if not isinstance(feature, str) or not re.fullmatch(r"[A-Za-z0-9_/?:-]+", feature):
                    raise SuiteRouteError("invalid board Cargo feature")
            runtime = path.parent / batch["board_config"]
            build = path.parent / batch["build_config"]
            case = _RuntimeCase(
                "arceos-board", None, suite["board"], name, runtime.parent, build.parent, runtime, build
            )
            result.append((case, batch))
    return result


def _discover_arceos_board_cases(workspace_root: Path) -> list[_RuntimeCase]:
    root = workspace_root / ARCEOS_BOARD_ROOT
    cases = [case for case, _ in _arceos_board_suite_batches(workspace_root)]
    declared = tuple(path.parent for path in root.glob("*/suite.toml"))
    return cases + _discover_board_runtime_cases(root, "arceos", excluded=declared)


def _rust_board_selections(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    path: Path,
) -> list[SuiteSelection]:
    relative = path.relative_to(ARCEOS_RUST_COMMON)
    shared = relative.parts[:1] != ("src",) or relative.name in {"main.rs", "lib.rs", "runner.rs", "suite.rs"}
    parts = list(relative.with_suffix("").parts[1:]) if relative.parts else []
    if parts and parts[-1] == "mod":
        parts.pop()
    module = "::".join(["crate", *parts]) + "::"
    cases = [
        case for case, batch in _arceos_board_suite_batches(workspace_root)
        if batch["executor"] == "rust" and (
            shared or any(test["entry"].startswith(module) for test in batch["tests"])
        )
    ]
    return _runtime_selections(registrations, path, cases)


def _runtime_files(root: Path, pattern: str, excluded: Sequence[Path]) -> list[Path]:
    return sorted(
        path for path in root.rglob(pattern)
        if not any(path.is_relative_to(directory) for directory in excluded)
    )


def _axvisor_boot_groups(root: Path, excluded: Sequence[Path]):
    """Read caller-owned membership; CI and axbuild keep the same group identity."""
    owned = {}
    groups = {}
    for manifest in _runtime_files(root, "boot-group.toml", excluded):
        document = _toml_document(manifest)
        identity = document.get("id", "")
        members = document.get("cases", [])
        timeout = document.get("timeout")
        if (set(document) != {"id", "cases", "timeout"}
                or not isinstance(identity, str) or not identity or identity.strip() != identity
                or any(part in {"", ".", ".."} for part in identity.split("/"))
                or not isinstance(timeout, int) or isinstance(timeout, bool) or timeout <= 0
                or not isinstance(members, list) or not members):
            raise SuiteRouteError(f"invalid boot group: {manifest}")
        if identity in groups:
            raise SuiteRouteError(f"duplicate boot group ID: {identity}")
        names = set()
        for member in members:
            if not isinstance(member, str) or Path(member).is_absolute():
                raise SuiteRouteError(f"invalid boot group member: {manifest}")
            runtime = (manifest.parent / member).resolve()
            if (
                runtime in owned
                or not runtime.is_file()
                or not runtime.name.startswith("qemu-")
                or any(runtime.is_relative_to(directory) for directory in excluded)
            ):
                raise SuiteRouteError(f"duplicate or missing boot group member: {runtime}")
            metadata = _toml_document(runtime).get("axbuild", {})
            member_id = metadata.get("id", "")
            if (not isinstance(member_id, str) or member_id.strip() != member_id
                    or metadata.get("standalone", False)):
                raise SuiteRouteError(f"invalid boot group member metadata: {runtime}")
            if "checks" in metadata:
                raise SuiteRouteError(f"boot group requires complete inline runtime: {runtime}")
            parsed = _parse_qemu_config_name(runtime.stem)
            if parsed is None or _nearest_qemu_build_config(runtime.parent, root, *parsed) is None:
                raise SuiteRouteError(f"boot group member has no build wrapper: {runtime}")
            name = member_id.removeprefix(identity + "/")
            if not member_id.startswith(identity + "/") or name in {"", ".", ".."} or "/" in name or name in names:
                raise SuiteRouteError(f"invalid boot group member ID: {runtime}")
            names.add(name)
            owned[runtime] = (manifest, identity)
        groups[identity] = manifest
    for runtime in _runtime_files(root, "qemu-*.toml", excluded):
        containing = [manifest for manifest in groups.values() if _is_prefix(runtime, manifest.parent)]
        if containing and runtime.resolve() not in owned and not _toml_document(runtime).get("axbuild", {}).get("standalone", False):
            raise SuiteRouteError(f"runtime missing from boot group: {runtime}")
    return owned


def _discover_runtime_cases(
    root: Path, os_name: str, *, excluded: Sequence[Path] = (),
) -> list[_RuntimeCase]:
    cases = []
    qemu_kind = f"{os_name}-qemu"
    boot_members = _axvisor_boot_groups(root, excluded) if os_name == "axvisor" else {}
    for runtime_config in _runtime_files(root, "qemu-*.toml", excluded):
        parsed = _parse_qemu_config_name(runtime_config.stem)
        if parsed is None:
            continue
        if (
            os_name == "starry"
            and _toml_document(runtime_config).get("axbuild", {}).get("standalone", False)
        ):
            continue
        arch, variant = parsed
        build_config = _nearest_qemu_build_config(
            runtime_config.parent,
            root,
            arch,
            variant,
        )
        if build_config is None:
            continue
        wrapper_dir = build_config.parent
        if os_name == "starry":
            case = _starry_case_id(runtime_config.parent.relative_to(root).as_posix())
        else:
            base_case = (
                wrapper_dir.name
                if runtime_config.parent == wrapper_dir
                else runtime_config.parent.name
            )
            case = f"{base_case}-{variant}" if variant else base_case
        if os_name == "axvisor" and root.parent.name == "apps":
            group_root = root / runtime_config.relative_to(root).parts[0]
            case = runtime_config.parent.relative_to(group_root).as_posix()
        references = _toml_document(runtime_config).get("axbuild", {})
        if os_name == "axvisor" and "checks" in references and root.parent.name != "apps":
            case = runtime_config.parent.relative_to(root).as_posix()
        case = references.get("id", case)
        runtime_case = _RuntimeCase(
            kind=qemu_kind,
            arch=arch,
            board=None,
            case=case,
            case_dir=runtime_config.parent,
            wrapper_dir=wrapper_dir,
            runtime_config=runtime_config,
            build_config=build_config,
        )
        if runtime_config.resolve() in boot_members:
            manifest, group_id = boot_members[runtime_config.resolve()]
            cases.append(replace(runtime_case, runtime_config=manifest, case_dir=manifest.parent, check=runtime_config))
        elif os_name == "axvisor" and "checks" in references:
            if not references["checks"]:
                raise SuiteRouteError(f"empty runtime check list: {runtime_config}")
            names = set()
            for relative in references["checks"]:
                check = runtime_config.parent / relative
                if check.stem in names or not check.is_file():
                    raise SuiteRouteError(f"invalid or duplicate runtime check: {check}")
                names.add(check.stem)
                cases.append(replace(runtime_case, case=f"{case}/{check.stem}", check=check))
        elif os_name == "axvisor" and references.get("aliases"):
            for alias in references["aliases"]:
                cases.append(replace(runtime_case, case=f"{case}/{alias}", check=runtime_config))
        else:
            cases.append(runtime_case)

    return cases + _discover_board_runtime_cases(root, os_name, excluded=excluded)


def _discover_board_runtime_cases(
    root: Path, os_name: str, *, excluded: Sequence[Path] = (),
) -> list[_RuntimeCase]:
    cases = []
    for runtime_config in _runtime_files(root, "board-*.toml", excluded):
        build_config = _nearest_board_build_config(runtime_config.parent, root)
        if build_config is None:
            continue
        wrapper_dir = build_config.parent
        relative_case = runtime_config.parent.relative_to(wrapper_dir)
        # AxVisor selectors are relative to the selected test group when the
        # runtime and build configurations share a directory, as in axbuild.
        # Benchmarks already use the suite root as their normal group root.
        case_root = root
        if os_name == "axvisor" and root.parent.name == "apps":
            case_root = root / runtime_config.relative_to(root).parts[0]
        case = (
            relative_case.as_posix()
            if relative_case.parts
            else wrapper_dir.relative_to(case_root).as_posix()
        )
        if os_name == "axvisor" and root.parent.name == "apps":
            case = runtime_config.parent.relative_to(case_root).as_posix()
        if os_name == "arceos":
            case = runtime_config.parent.name
        if os_name == "starry":
            case = _starry_board_case_id(case)
        references = _toml_document(runtime_config).get("axbuild", {})
        if os_name == "axvisor" and "checks" in references:
            case = runtime_config.parent.relative_to(case_root).as_posix()
        case = references.get("id", case)
        cases.append(
            _RuntimeCase(
                kind=f"{os_name}-board",
                arch=None,
                board=runtime_config.stem.removeprefix("board-"),
                case=case,
                case_dir=runtime_config.parent,
                wrapper_dir=wrapper_dir,
                runtime_config=runtime_config,
                build_config=build_config,
            )
        )
    return cases


def _references_runtime_input(case: _RuntimeCase, changed: Path, workspace_root: Path) -> bool:
    """Route shared declared files to every consumer, independent of folder names."""
    pending = [case.runtime_config, case.build_config]
    sidecar = case.case_dir / "host-initramfs.toml"
    if sidecar.is_file():
        pending.append(sidecar)
    seen: set[Path] = set()
    while pending:
        source = pending.pop().resolve()
        if source in seen:
            continue
        seen.add(source)
        if source.is_dir():
            if _is_prefix(changed.resolve(), source):
                return True
            continue
        if not source.is_file():
            continue
        if changed.resolve() == source:
            return True
        if source.suffix != ".toml":
            # A probe may import helpers alongside itself. Conservatively keep
            # that explicitly referenced helper directory in its consumer set.
            if _is_prefix(changed.resolve(), source.parent):
                return True
            continue
        document = _toml_document(source)
        if source == case.runtime_config.resolve() and case.check is not None:
            pending.append(case.check)
        else:
            for entry in document.get("axbuild", {}).get("checks", []):
                pending.append(source.parent / entry)
        for entry in document.get("requires", []) + document.get("axbuild", {}).get("requires", []):
            pending.append(source.parent / entry)
        for entry in document.get("vm_configs", []):
            pending.append(workspace_root / str(entry).replace("${workspace}/", ""))
        # Preflight argv is workspace-relative. Include the script's adjacent
        # policy files, but not unrelated cases in subdirectories below it.
        for argument in document.get("qemu_preflight", []):
            tool = workspace_root / argument
            if tool.parent == changed.parent and tool.is_file():
                return True
        probe = document.get("host_http_probe", {}).get("probe_script")
        if probe:
            pending.append(source.parent / probe)
        assets = document.get("host_http_probe", {}).get("asset_dir")
        if assets:
            pending.append(source.parent / assets)
    return False


def _matching_runtime_cases(
    cases: Sequence[_RuntimeCase], path: Path, workspace_root: Path | None = None,
) -> list[_RuntimeCase]:
    if workspace_root is not None:
        dependencies = [case for case in cases if _references_runtime_input(case, path, workspace_root)]
        if dependencies:
            return dependencies

    exact = [
        runtime_case
        for runtime_case in cases
        if path in {runtime_case.runtime_config, runtime_case.build_config}
    ]
    if exact:
        return exact

    case_matches = [
        runtime_case
        for runtime_case in cases
        if _is_prefix(path, runtime_case.case_dir)
    ]
    if case_matches:
        deepest = max(len(runtime_case.case_dir.parts) for runtime_case in case_matches)
        return [
            runtime_case
            for runtime_case in case_matches
            if len(runtime_case.case_dir.parts) == deepest
        ]

    wrapper_matches = [
        runtime_case
        for runtime_case in cases
        if _is_prefix(path, runtime_case.wrapper_dir)
    ]
    if wrapper_matches:
        deepest = max(
            len(runtime_case.wrapper_dir.parts) for runtime_case in wrapper_matches
        )
        return [
            runtime_case
            for runtime_case in wrapper_matches
            if len(runtime_case.wrapper_dir.parts) == deepest
        ]
    return []


def _starry_grouped_subcase(
    root: Path,
    path: Path,
    cases: Sequence[_RuntimeCase],
) -> tuple[list[_RuntimeCase], str] | None:
    system_root = root / "qemu/standard/system"
    if not system_root.is_dir():
        system_root = root / "qemu/system"
    if not _is_prefix(path, system_root):
        return None
    relative = path.relative_to(system_root)
    if len(relative.parts) < 2:
        return None
    subcase = relative.parts[0]
    for directory in (path.parent, *path.parents):
        if directory == system_root:
            break
        if _is_prefix(directory, system_root) and (directory / "CMakeLists.txt").is_file():
            subcase = directory.name
            # Nested dependency projects belong to the outer suite project.
    matching = [
        runtime_case
        for runtime_case in cases
        if runtime_case.kind == "starry-qemu" and runtime_case.case == "qemu/system"
    ]
    return matching, f"qemu/{subcase}"


def _starry_project_board_consumers(
    path: Path, cases: Sequence[_RuntimeCase]
) -> list[_RuntimeCase]:
    """Follow explicit CMake source reuse instead of copying project names."""
    project = next((directory for directory in (path.parent, *path.parents)
        if (directory / "CMakeLists.txt").is_file()), None)
    if project is None:
        return []
    consumers = []
    for case in cases:
        if case.kind != "starry-board":
            continue
        for cmake in case.case_dir.rglob("CMakeLists.txt"):
            content = cmake.read_text(encoding="utf-8")
            references = re.findall(
                r'(?:\$\{CMAKE_CURRENT_(?:LIST|SOURCE)_DIR\}/|\.\./)[^\s"\x27;)<>]+',
                content,
            )
            if any(_is_prefix((cmake.parent / re.sub(
                r'^\$\{CMAKE_CURRENT_(?:LIST|SOURCE)_DIR\}/', '', reference
            )).resolve(), project) for reference in references):
                consumers.append(case)
                break
    return consumers


def _nearest_qemu_build_config(
    start: Path,
    root: Path,
    arch: str,
    variant: str | None,
) -> Path | None:
    suffix = f"-{variant}" if variant else ""
    filename = f"build-{ARCH_TARGETS[arch]}{suffix}.toml"
    for directory in (start, *start.parents):
        if directory == root.parent:
            break
        candidate = directory / filename
        if candidate.is_file():
            return candidate
        if directory == root:
            break
    return None


def _nearest_board_build_config(start: Path, root: Path) -> Path | None:
    for directory in (start, *start.parents):
        if directory == root.parent:
            break
        candidates = sorted(directory.glob("build-*.toml"))
        if len(candidates) == 1:
            return candidates[0]
        if len(candidates) > 1:
            return None
        if directory == root:
            break
    return None


def _registered_template(
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
    *,
    kind: str,
    arch: str | None = None,
    board: str | None = None,
    case: str | None = None,
    group: str | None = None,
) -> dict[str, Any] | None:
    matches = []
    for check, registration in registrations:
        if registration["kind"] != kind:
            continue
        if registration.get("group") != group:
            continue
        if arch is not None and registration.get("arch") != arch:
            continue
        if board is not None and registration.get("board") != board:
            continue
        registered_cases = registration.get("cases")
        if registered_cases and case not in registered_cases:
            if not (
                kind == "axvisor-qemu" and case is not None
                and any(case.startswith(parent + "/") for parent in registered_cases)
            ):
                continue
        matches.append(check)
    if len(matches) > 1:
        ids = ", ".join(sorted(check["id"] for check in matches))
        raise SuiteRouteError(
            f"suite capability kind={kind} arch={arch} board={board} case={case} "
            f"is registered by multiple checks: {ids}"
        )
    return matches[0] if matches else None


def _suite_registrations(
    checks: Sequence[dict[str, Any]],
) -> list[tuple[dict[str, Any], dict[str, Any]]]:
    return [
        (check, registration)
        for check in checks
        for registration in check.get("suite", ())
    ]


def _validate_starry_app_registrations(
    workspace_root: Path,
    registrations: Sequence[tuple[dict[str, Any], dict[str, Any]]],
) -> None:
    for check, registration in registrations:
        if registration["kind"] not in STARRY_APP_SUITE_KINDS:
            continue
        cases = registration.get("cases")
        if not cases:
            raise SuiteRouteError(
                f"check '{check['id']}' starry app registration must declare cases"
            )
        for case in cases:
            case_dir = workspace_root / STARRY_APP_SUITE_ROOT / case
            if not case_dir.is_dir():
                raise SuiteRouteError(
                    f"check '{check['id']}' registers missing Starry app case "
                    f"`{case}` under {STARRY_APP_SUITE_ROOT}"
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


def _ktest_config_fields(kind: str) -> tuple[str, ...]:
    """Config files one ktest execution unit declares besides package and test."""
    if kind == KTEST_QEMU_KIND:
        return ("config", "qemu_config")
    return ("config", "board_config")


def _ktest_declared_paths(registration: dict[str, Any]) -> tuple[Path, ...]:
    return tuple(
        Path(value)
        for value in (
            registration.get(field)
            for field in _ktest_config_fields(registration["kind"])
        )
        if isinstance(value, str) and value
    )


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


def _toml_document(path: Path) -> dict[str, Any]:
    try:
        return tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise SuiteRouteError(f"cannot read {path.as_posix()}: {error}") from error


def _selection(
    template: dict[str, Any],
    platform: str,
    case: str,
    command: str,
    path: Path,
    *,
    batch_key: tuple[str, str | None, Path] | None = None,
    batch_cases: tuple[str, ...] = (),
    batch_command: str | None = None,
) -> SuiteSelection:
    row_id = _slugify(f"suite-{template['id']}-{case}")
    return SuiteSelection(
        template_id=template["id"],
        row_id=row_id,
        leaf_name=f"{platform} · {case}",
        command=command,
        source_path=path.as_posix(),
        batch_key=batch_key,
        batch_cases=batch_cases,
        batch_command=batch_command,
    )


def _platform_label(template: dict[str, Any]) -> str:
    return template["name"].split(" · ", maxsplit=1)[0]


def _kind_os(kind: str) -> str:
    return kind.split("-", maxsplit=1)[0]


def _case_variant(case: str) -> str | None:
    for component in Path(case).parts:
        if component in {"vmx", "svm"}:
            return component
    suffix = case.rsplit("-", maxsplit=1)[-1]
    return suffix if suffix in {"vmx", "svm"} else None


def _parse_qemu_config_name(stem: str) -> tuple[str, str | None] | None:
    if not stem.startswith("qemu-"):
        return None
    value = stem.removeprefix("qemu-")
    for arch in ARCH_TARGETS:
        if value == arch:
            return arch, None
        if value.startswith(f"{arch}-"):
            return arch, value.removeprefix(f"{arch}-")
    return None


def _arches_for_path(path: Path) -> set[str]:
    rendered = path.as_posix().casefold()
    arches = set()
    for arch, target in ARCH_TARGETS.items():
        if re.search(rf"(^|[^a-z0-9]){re.escape(arch)}([^a-z0-9]|$)", rendered):
            arches.add(arch)
        if target.casefold() in rendered:
            arches.add(arch)
    if "riscv64gc" in rendered:
        arches.add("riscv64")
    if "riscv32gc" in rendered or "riscv32imac" in rendered:
        arches.add("riscv32")
    return arches


def _arch_sort_key(arch: str) -> int:
    return list(ARCH_TARGETS).index(arch)


def _slugify(value: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", value.casefold()).strip("-")


def _is_prefix(path: Path, prefix: Path) -> bool:
    return path == prefix or prefix in path.parents
