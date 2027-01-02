#!/usr/bin/env python3

import json
import re
import subprocess
import tomllib
from collections import defaultdict
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, replace
from pathlib import Path

from ci_images import IMAGES
from ci_suite_paths import SYSTEM_SUITE_ROOTS, system_suite_os

ARCH_TARGETS = {
    "aarch64": "aarch64-unknown-none-softfloat",
    "x86_64": "x86_64-unknown-none",
    "riscv64": "riscv64gc-unknown-none-elf",
    "loongarch64": "loongarch64-unknown-none-softfloat",
}
OS_ROOT_PACKAGES = {
    "arceos": "arceos-test-suit",
    "starry": "axplat-dyn-starry",
    "axvisor": "axplat-dyn-axvisor",
}
ARCEOS_KTEST_EXCLUDED_PACKAGES = {"starry", "axvisor"}

FULL_PATHS = {
    Path("Cargo.toml"),
    Path("release-plz.toml"),
    Path("rust-toolchain"),
    Path("rust-toolchain.toml"),
    Path("drivers/net/aic8800/firmware.sha256"),
    *(Path(path) for _, files in IMAGES.values() for path in files if path.startswith("apps/")),
}
SOFT_GLOBAL_PATHS = {Path("Cargo.lock")}
FULL_PREFIXES = (
    Path(".cargo"),
    Path(".github/ci"),
    Path(".github/workflows"),
    Path("tools/axbuild"),
    Path("tools/ci"),
    Path("tools/xtask"),
    Path("tools/targets"),
)
IGNORED_APP_PREFIX = Path("apps")
TEST_SUITE_PATHS = (
    *((root, name) for name, root in SYSTEM_SUITE_ROOTS.items()),
    # AxVisor nightly cases migrated out of `tests/system/axvisor`; their paths
    # are still a registered AxVisor suite and must route to the same checks
    # instead of being ignored as ordinary `apps/**` files.
    (Path("apps/axvisor"), "axvisor"),
    # Script-driven ArceOS benchmarks are owned by the nightly suite, not
    # ordinary CI packages or `cargo xtask arceos test` cases.
    (Path("tests/benchmarks/arceos"), "arceos"),
    # Real board performance cases live outside `tests/system`, but their paths are
    # still a registered AxVisor suite: PR routing must select the same checks
    # instead of silently ignoring them as ordinary `apps/**` files.
    (Path("tests/benchmarks/axvisor"), "axvisor"),
    # Starry nightly performance apps live under `tests/benchmarks/starry`; their
    # paths must route to the same nightly checks instead of being ignored.
    (Path("tests/benchmarks/starry"), "starry"),
)
BOARD_ROOT = Path("platforms/axplat-dyn/boards")
AppInputs = tuple[tuple[Path, str], ...]

# These Starry device adapters and the shared transport crate feed the mixed
# QEMU guests. Their other Cargo consumers also need normal package routing.
STARRY_IVSHMEM_DEVICE_INPUTS = frozenset(
    {
        Path("kernels/starry/src/pseudofs/dev/ivshmem.rs"),
        Path("kernels/starry/src/pseudofs/dev/ivshmem_session.rs"),
    }
)

ARCH_PATH_ALIASES = {
    "aarch64": (
        "a1000",
        "orangepi-5-plus",
        "phytiumpi",
        "rdk-s100",
        "rk3568",
        "rk3588",
        "roc-rk3568-pc",
        "rock-4d",
        "tac-e400",
    ),
    "x86_64": ("asus-nuc15crh",),
    "riscv64": (
        "aka-00-sg2002",
        "k230",
        "licheerv-nano-sg2002",
        "sg2002",
        "visionfive2",
    ),
    "loongarch64": ("jl-lsgd2k10", "ls2k1000"),
}


class ImpactError(ValueError):
    """Raised when a PR impact cannot be classified without losing coverage."""


@dataclass(frozen=True)
class SystemSince:
    os_name: str
    base_commit: str


@dataclass(frozen=True)
class CiImpact:
    full: bool
    reason: str
    changed_paths: tuple[str, ...]
    ignored_markdown: tuple[str, ...] = ()
    ignored_apps: tuple[str, ...] = ()
    changed_packages: tuple[str, ...] = ()
    affected_packages: tuple[str, ...] = ()
    affected_oses: tuple[str, ...] = ()
    input_selections: tuple[str, ...] = ()
    test_suite_paths: tuple[str, ...] = ()
    exclusive: bool = False
    targets: tuple[str, ...] = ()
    system_since: SystemSince | None = None

    @classmethod
    def full_selection(
        cls,
        reason: str,
        changed_paths: Iterable[Path | str] = (),
        *,
        ignored_markdown: Iterable[str] = (),
        ignored_apps: Iterable[str] = (),
    ) -> "CiImpact":
        return cls(
            full=True,
            reason=reason,
            changed_paths=_sorted_path_strings(changed_paths),
            ignored_markdown=tuple(sorted(set(ignored_markdown))),
            ignored_apps=tuple(sorted(set(ignored_apps))),
            affected_oses=tuple(OS_ROOT_PACKAGES),
            targets=tuple(
                f"{os_name}:{arch}"
                for os_name in OS_ROOT_PACKAGES
                for arch in ARCH_TARGETS
            ),
        )


@dataclass(frozen=True)
class PackagePathEntry:
    package_id: str
    name: str
    relative_dir: Path


def analyze_pull_request(
    workspace_root: Path, since_ref: str, *, ci_package_roots: tuple[Path, ...] = ()
) -> CiImpact:
    """Analyze one PR diff, falling back to the full matrix on uncertainty."""
    try:
        changed_paths = changed_paths_since(workspace_root, since_ref)
        if not changed_paths:
            return CiImpact.full_selection("the pull request diff is empty")
        app_inputs = _suite_app_inputs(workspace_root, changed_paths)
        ignored_markdown, ignored_apps, relevant = _partition_ignored(
            changed_paths, ci_package_roots, app_inputs
        )
        if not relevant:
            return CiImpact(
                full=False,
                reason="only ignored Markdown or app paths changed",
                changed_paths=_sorted_path_strings(changed_paths),
                ignored_markdown=tuple(sorted(ignored_markdown)),
                ignored_apps=tuple(sorted(ignored_apps)),
            )
        soft_global_inputs, impact_paths = _partition_soft_global_inputs(relevant)
        if not impact_paths:
            return CiImpact.full_selection(
                _soft_only_full_reason(soft_global_inputs),
                changed_paths,
                ignored_markdown=ignored_markdown,
                ignored_apps=ignored_apps,
            )
        full_reason = _pre_metadata_full_reason(workspace_root, impact_paths)
        if full_reason is not None:
            return CiImpact.full_selection(
                full_reason,
                changed_paths,
                ignored_markdown=ignored_markdown,
                ignored_apps=ignored_apps,
            )
        metadata_by_arch = (
            {}
            if all(
                _is_known_input_path(path, app_inputs)
                and not _is_declared_package_path(path, ci_package_roots)
                for path in impact_paths
            )
            else load_metadata_by_arch(workspace_root)
        )
        impact = analyze_changed_paths(
            workspace_root,
            changed_paths,
            metadata_by_arch,
            ci_package_roots=ci_package_roots,
        )
        system_since = _verified_system_since(workspace_root, since_ref, impact)
        return replace(impact, system_since=system_since)
    except (
        ImpactError,
        OSError,
        UnicodeError,
        subprocess.SubprocessError,
        json.JSONDecodeError,
    ) as error:
        return CiImpact.full_selection(
            f"impact analysis failed: {error}",
            locals().get("changed_paths", ()),
            ignored_markdown=locals().get("ignored_markdown", ()),
            ignored_apps=locals().get("ignored_apps", ()),
        )


def _verified_system_since(
    workspace_root: Path, since_ref: str, impact: CiImpact
) -> SystemSince | None:
    if impact.full or not impact.exclusive:
        return None
    # Check every path, including Markdown, ignored apps, and Cargo.lock. A
    # change ignored by matrix routing may still affect a system group.
    oses = {system_suite_os(Path(path)) for path in impact.changed_paths}
    if len(oses) != 1:
        return None
    os_name, = oses
    if os_name is None:
        return None
    try:
        merge_bases = subprocess.run(
            ["git", "merge-base", "--all", "--", since_ref, "HEAD"],
            cwd=workspace_root, check=True, capture_output=True,
        ).stdout.decode("ascii").splitlines()
        if len(merge_bases) != 1:
            return None
        base, = merge_bases
        # Re-use the exact merge base at execution time. Compare the complete
        # path list to modifications only: with rename detection disabled,
        # every move appears as an add/delete and disqualifies the diff.
        modified = _git_diff_paths(workspace_root, (base, "HEAD"), ("--diff-filter=M",))
        if _sorted_path_strings(modified) == impact.changed_paths:
            return SystemSince(os_name, base)
    except (ImpactError, OSError, UnicodeError, subprocess.SubprocessError):
        pass
    return None


def changed_paths_since(workspace_root: Path, since_ref: str) -> list[Path]:
    if not since_ref.strip():
        raise ImpactError("the incremental base revision is empty")
    return _git_diff_paths(workspace_root, (f"{since_ref}...HEAD",))


def _git_diff_paths(
    workspace_root: Path, revisions: tuple[str, ...], options: tuple[str, ...] = ()
) -> list[Path]:
    command = [
        "git",
        "diff",
        "--name-only",
        "--no-renames",
        *options,
        "-z",
        *revisions,
        "--",
    ]
    result = subprocess.run(
        command,
        cwd=workspace_root,
        check=True,
        capture_output=True,
    )
    return [
        _normalize_relative_path(Path(raw.decode("utf-8")))
        for raw in result.stdout.split(b"\0")
        if raw
    ]


def load_workspace_package_roots(workspace_root: Path) -> dict[str, Path]:
    """Read member names and paths without resolving target dependencies."""
    workspace_root = workspace_root.resolve()
    command = [
        "cargo",
        "metadata",
        "--format-version",
        "1",
        "--locked",
        "--no-deps",
        "--manifest-path",
        str(workspace_root / "Cargo.toml"),
    ]
    try:
        result = subprocess.run(
            command, cwd=workspace_root, check=True, text=True, capture_output=True
        )
        entries = _workspace_package_index(workspace_root, json.loads(result.stdout))
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or "").strip() or str(error)
        raise ImpactError(
            f"failed to read Cargo workspace members: {detail}"
        ) from error
    except (KeyError, TypeError, ValueError) as error:
        raise ImpactError(f"invalid Cargo workspace metadata: {error}") from error
    return {entry.name: entry.relative_dir for entry in entries}


def load_metadata_by_arch(workspace_root: Path) -> dict[str, dict]:
    metadata_by_arch = {}
    for arch, target in ARCH_TARGETS.items():
        command = [
            "cargo",
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--all-features",
            "--filter-platform",
            target,
            "--manifest-path",
            str(workspace_root / "Cargo.toml"),
        ]
        result = subprocess.run(
            command,
            cwd=workspace_root,
            check=True,
            text=True,
            capture_output=True,
        )
        metadata_by_arch[arch] = json.loads(result.stdout)
    return metadata_by_arch


def analyze_changed_paths(
    workspace_root: Path,
    changed_paths: Iterable[Path],
    metadata_by_arch: Mapping[str, dict],
    *,
    ci_package_roots: tuple[Path, ...] = (),
) -> CiImpact:
    """Classify already-resolved changed paths using target-specific metadata."""
    workspace_root = workspace_root.resolve()
    paths = sorted({_normalize_relative_path(path) for path in changed_paths})
    try:
        app_inputs = _suite_app_inputs(workspace_root, paths)
    except (OSError, ImpactError) as error:
        return CiImpact.full_selection(f"cannot resolve suite inputs: {error}", paths)
    ignored_markdown, ignored_apps, relevant_paths = _partition_ignored(
        paths, ci_package_roots, app_inputs
    )
    soft_global_inputs, impact_paths = _partition_soft_global_inputs(relevant_paths)

    if soft_global_inputs and not impact_paths:
        return CiImpact.full_selection(
            _soft_only_full_reason(soft_global_inputs),
            paths,
            ignored_markdown=ignored_markdown,
            ignored_apps=ignored_apps,
        )

    full_reason = _pre_metadata_full_reason(workspace_root, impact_paths)
    if full_reason is not None:
        return CiImpact.full_selection(
            full_reason,
            paths,
            ignored_markdown=ignored_markdown,
            ignored_apps=ignored_apps,
        )

    try:
        changed_package_ids: set[str] = set()
        changed_package_names: set[str] = set()
        input_selections: set[str] = set()
        test_suite_paths: set[str] = set()
        package_paths: list[Path] = []
        unknown_paths: list[Path] = []

        for path in impact_paths:
            if path in STARRY_IVSHMEM_DEVICE_INPUTS or _is_prefix(
                path, Path("components/virtualization/axivshmem")
            ):
                input_selections.add("axvisor:qemu:aarch64")
            if test_suite_os(path) is not None:
                test_suite_paths.add(path.as_posix())
                known_input = True
            else:
                known_inputs = _known_input_selections(path, app_inputs)
                input_selections.update(known_inputs)
                known_input = bool(known_inputs)
            # Explicit package dependencies also apply to files already
            # routed through an OS input or a precise suite selection.
            if not known_input or _is_declared_package_path(path, ci_package_roots):
                package_paths.append(path)

        package_index = []
        if package_paths:
            if not metadata_by_arch:
                raise ImpactError("cargo metadata is empty")
            package_index = _workspace_package_index(
                workspace_root, next(iter(metadata_by_arch.values()))
            )
        for path in package_paths:
            package = _package_for_path(path, package_index)
            if package is not None:
                changed_package_ids.add(package.package_id)
                changed_package_names.add(package.name)
                continue
            unknown_paths.append(path)

        if unknown_paths:
            unknown = ", ".join(path.as_posix() for path in unknown_paths)
            return CiImpact.full_selection(
                f"changed path is outside known packages and OS inputs: {unknown}",
                paths,
                ignored_markdown=ignored_markdown,
                ignored_apps=ignored_apps,
            )

        targets = {
            target
            for selection in input_selections
            for target in _input_selection_targets(selection)
        }
        affected_names = set(changed_package_names)
        affected_oses: set[str] = set()
        for arch in ARCH_TARGETS if changed_package_ids else ():
            metadata = metadata_by_arch.get(arch)
            if metadata is None:
                raise ImpactError(f"missing cargo metadata for {arch}")
            affected_ids, id_to_name = _affected_package_ids(
                metadata, changed_package_ids
            )
            affected_names.update(
                id_to_name[package_id]
                for package_id in affected_ids
                if package_id in id_to_name
            )
            root_ids = _os_root_package_ids(metadata)
            for os_name, root_id in root_ids.items():
                if root_id in affected_ids:
                    affected_oses.add(os_name)
            if _affected_axtest_runs_in_arceos_ci(metadata, affected_ids, arch):
                targets.add(f"arceos:{arch}")

        for os_name in affected_oses:
            targets.update(f"{os_name}:{arch}" for arch in ARCH_TARGETS)

        return CiImpact(
            full=False,
            reason=_resolved_impact_reason(soft_global_inputs),
            changed_paths=_sorted_path_strings(paths),
            ignored_markdown=tuple(sorted(ignored_markdown)),
            ignored_apps=tuple(sorted(ignored_apps)),
            changed_packages=tuple(sorted(changed_package_names)),
            affected_packages=tuple(sorted(affected_names)),
            affected_oses=tuple(
                os_name for os_name in OS_ROOT_PACKAGES if os_name in affected_oses
            ),
            input_selections=tuple(sorted(input_selections)),
            test_suite_paths=tuple(sorted(test_suite_paths)),
            exclusive=bool(test_suite_paths)
            and len(test_suite_paths) == len(impact_paths)
            and not changed_package_ids,
            targets=tuple(sorted(targets, key=_target_sort_key)),
        )
    except (KeyError, TypeError, ValueError) as error:
        return CiImpact.full_selection(
            f"invalid cargo metadata: {error}",
            paths,
            ignored_markdown=ignored_markdown,
            ignored_apps=ignored_apps,
        )


def render_summary(
    impact: CiImpact,
    selected_check_ids: Sequence[str],
    skipped_check_ids: Sequence[str],
) -> str:
    mode = "full fallback" if impact.full else "incremental"
    lines = [
        "## PR CI impact",
        "",
        f"- Mode: **{mode}**",
        f"- Reason: {impact.reason}",
        f"- Changed paths: {_render_values(impact.changed_paths)}",
        f"- Ignored Markdown: {_render_values(impact.ignored_markdown)}",
        f"- Ignored apps: {_render_values(impact.ignored_apps)}",
        f"- Changed packages: {_render_values(impact.changed_packages)}",
        f"- Affected packages: {_render_values(impact.affected_packages)}",
        f"- Affected OSes: {_render_values(impact.affected_oses)}",
        f"- Precise inputs: {_render_values(impact.input_selections)}",
        f"- Test suites: {_render_values(impact.test_suite_paths)}",
        f"- Exclusive selection: `{str(impact.exclusive).lower()}`",
        f"- OS/arch targets: {_render_values(impact.targets)}",
        f"- Selected checks ({len(selected_check_ids)}): {_render_values(selected_check_ids)}",
        f"- Skipped checks ({len(skipped_check_ids)}): {_render_values(skipped_check_ids)}",
        "",
    ]
    return "\n".join(lines)


def _suite_app_inputs(workspace_root: Path, paths: Iterable[Path]) -> AppInputs:
    """Index external dependencies, not cases. xtask owns precise selection."""
    if not any(_is_prefix(path, IGNORED_APP_PREFIX) for path in paths):
        return ()
    root = workspace_root.resolve()
    edges = set()
    for os_name, directory in SYSTEM_SUITE_ROOTS.items():
        for env in ("qemu", "board"):
            for policy in (root / directory / env).rglob("suite-policy.toml"):
                for target, dependency in _policy_inputs(root, policy):
                    if _is_prefix(dependency, IGNORED_APP_PREFIX):
                        route = f"{os_name}:{env}:{target}" if target else f"{os_name}:all"
                        edges.add((dependency, route))
    return tuple(sorted(edges))


def _policy_inputs(root: Path, policy: Path) -> Iterable[tuple[str, Path]]:
    # No target on a shared rule: conservatively select the whole OS. Resolve
    # relative to the declaring policy even when the changed file was deleted.
    try:
        with policy.open("rb") as source:
            doc = tomllib.load(source)
        rules = [("", doc.get("defaults", {})), *doc.get("target", {}).items()]
        for target, rule in rules:
            inputs = rule.get("inputs", [])
            if not isinstance(inputs, list):
                raise ValueError("expected an array of inputs")
            for item in inputs:
                if not isinstance(item, str) or Path(item).is_absolute():
                    raise ValueError("expected a relative input")
                yield target, (policy.parent / item).resolve().relative_to(root)
    except (ValueError, AttributeError, RuntimeError) as error:
        raise ImpactError(f"{policy}: invalid suite inputs: {error}") from error


def _partition_ignored(
    changed_paths: Iterable[Path], ci_package_roots: tuple[Path, ...], app_inputs: AppInputs
) -> tuple[set[str], set[str], list[Path]]:
    owned_app_roots = (
        *(root for root in ci_package_roots if _is_prefix(root, IGNORED_APP_PREFIX)),
        *(prefix for prefix, _ in app_inputs),
        *(prefix for prefix, _ in TEST_SUITE_PATHS),
    )
    ignored_markdown = set()
    ignored_apps = set()
    relevant = []
    for path in changed_paths:
        path = _normalize_relative_path(path)
        rendered = path.as_posix()
        if path.suffix.casefold() == ".md" and system_suite_os(path) is None:
            ignored_markdown.add(rendered)
        elif path not in FULL_PATHS and _is_prefix(path, IGNORED_APP_PREFIX) and not any(
            _is_prefix(path, prefix) for prefix in owned_app_roots
        ):
            ignored_apps.add(rendered)
        else:
            relevant.append(path)
    return ignored_markdown, ignored_apps, relevant


def _partition_soft_global_inputs(
    changed_paths: Iterable[Path],
) -> tuple[list[Path], list[Path]]:
    soft_global_inputs = []
    impact_paths = []
    for path in changed_paths:
        if path in SOFT_GLOBAL_PATHS:
            soft_global_inputs.append(path)
        else:
            impact_paths.append(path)
    return soft_global_inputs, impact_paths


def _soft_only_full_reason(soft_global_inputs: Sequence[Path]) -> str:
    rendered = ", ".join(f"`{path.as_posix()}`" for path in soft_global_inputs)
    return f"only soft global input {rendered} changed"


def _resolved_impact_reason(soft_global_inputs: Sequence[Path]) -> str:
    if not soft_global_inputs:
        return "pull request impact resolved"
    rendered = ", ".join(f"`{path.as_posix()}`" for path in soft_global_inputs)
    return (
        "pull request impact resolved; "
        f"soft global input {rendered} did not expand selection"
    )


def _requires_full_matrix(path: Path) -> bool:
    return path in FULL_PATHS or any(
        _is_prefix(path, prefix) for prefix in FULL_PREFIXES
    )


def _pre_metadata_full_reason(
    workspace_root: Path, changed_paths: Iterable[Path]
) -> str | None:
    for path in changed_paths:
        if _requires_full_matrix(path):
            return f"global CI input `{path.as_posix()}` changed"
        if path.name == "Cargo.toml" and not (workspace_root / path).is_file():
            return f"package manifest `{path.as_posix()}` was deleted"
    return None


def _workspace_package_index(
    workspace_root: Path, metadata: dict
) -> list[PackagePathEntry]:
    workspace_members = set(metadata["workspace_members"])
    entries = []
    for package in metadata["packages"]:
        if package["id"] not in workspace_members:
            continue
        manifest_path = Path(package["manifest_path"]).resolve()
        try:
            relative_dir = manifest_path.parent.relative_to(workspace_root)
        except ValueError as error:
            raise ImpactError(
                f"workspace package `{package['name']}` is outside the workspace"
            ) from error
        entries.append(PackagePathEntry(package["id"], package["name"], relative_dir))
    entries.sort(
        key=lambda entry: (-len(entry.relative_dir.parts), entry.name, entry.package_id)
    )
    return entries


def _package_for_path(
    path: Path, package_index: Sequence[PackagePathEntry]
) -> PackagePathEntry | None:
    for package in package_index:
        if path == package.relative_dir or _is_prefix(path, package.relative_dir):
            return package
    return None


def _affected_package_ids(
    metadata: dict, changed_package_ids: set[str]
) -> tuple[set[str], dict[str, str]]:
    workspace_members = set(metadata["workspace_members"])
    id_to_name = {
        package["id"]: package["name"]
        for package in metadata["packages"]
        if package["id"] in workspace_members
    }
    missing_changed = changed_package_ids - workspace_members
    if missing_changed:
        raise ImpactError(
            f"changed packages are missing from target metadata: {sorted(missing_changed)}"
        )
    resolve = metadata.get("resolve")
    if not isinstance(resolve, dict) or not isinstance(resolve.get("nodes"), list):
        raise ImpactError("cargo metadata did not provide a dependency graph")

    reverse_dependencies: dict[str, set[str]] = defaultdict(set)
    for node in resolve["nodes"]:
        node_id = node["id"]
        if node_id not in workspace_members:
            continue
        for dependency in node.get("deps", []):
            dependency_id = dependency["pkg"]
            if dependency_id in workspace_members:
                reverse_dependencies[dependency_id].add(node_id)

    affected = set()
    stack = list(changed_package_ids)
    while stack:
        package_id = stack.pop()
        if package_id in affected:
            continue
        affected.add(package_id)
        stack.extend(reverse_dependencies.get(package_id, ()))
    return affected, id_to_name


def _os_root_package_ids(metadata: dict) -> dict[str, str]:
    workspace_members = set(metadata["workspace_members"])
    names_to_ids: dict[str, list[str]] = defaultdict(list)
    for package in metadata["packages"]:
        if package["id"] in workspace_members:
            names_to_ids[package["name"]].append(package["id"])

    roots = {}
    for os_name, package_name in OS_ROOT_PACKAGES.items():
        ids = names_to_ids.get(package_name, [])
        if len(ids) != 1:
            raise ImpactError(
                f"expected exactly one workspace package `{package_name}`, found {len(ids)}"
            )
        roots[os_name] = ids[0]
    return roots


def _affected_axtest_runs_in_arceos_ci(
    metadata: dict, affected_ids: set[str], arch: str
) -> bool:
    workspace_members = set(metadata["workspace_members"])
    packages_by_id = {
        package["id"]: package
        for package in metadata["packages"]
        if package["id"] in workspace_members
    }
    axtest_ids = [
        package_id
        for package_id, package in packages_by_id.items()
        if package["name"] == "axtest"
    ]
    if not axtest_ids:
        return False
    if len(axtest_ids) != 1:
        raise ImpactError(
            f"expected exactly one workspace package `axtest`, found {len(axtest_ids)}"
        )
    axtest_id = axtest_ids[0]
    nodes_by_id = {node["id"]: node for node in metadata["resolve"]["nodes"]}

    for package_id in affected_ids:
        package = packages_by_id[package_id]
        if package["name"] in ARCEOS_KTEST_EXCLUDED_PACKAGES:
            continue
        node = nodes_by_id.get(package_id)
        if node is None:
            raise ImpactError(f"missing dependency node for `{package['name']}`")
        uses_axtest = any(
            dependency["pkg"] == axtest_id
            and any(
                dependency_kind.get("kind") == "dev"
                for dependency_kind in dependency.get("dep_kinds", [])
            )
            for dependency in node.get("deps", [])
        )
        if not uses_axtest:
            continue

        package_metadata = package.get("metadata") or {}
        if not isinstance(package_metadata, dict):
            raise ImpactError(f"invalid package metadata for `{package['name']}`")
        axtest_metadata = package_metadata.get("axtest", {})
        if not isinstance(axtest_metadata, dict):
            raise ImpactError(f"invalid axtest metadata for `{package['name']}`")
        runtime = axtest_metadata.get("runtime", "arceos")
        if runtime not in {"arceos", "starry", "axvisor", "board"}:
            raise ImpactError(
                f"unsupported axtest runtime `{runtime}` for `{package['name']}`"
            )
        if runtime == "board":
            continue
        if arch in _package_axtest_arches(package):
            return True
    return False


def _package_axtest_arches(package: dict) -> set[str]:
    package_metadata = package.get("metadata") or {}
    axtest_metadata = package_metadata.get("axtest", {})
    if not isinstance(axtest_metadata, dict):
        raise ImpactError(f"invalid axtest metadata for `{package['name']}`")
    declared_targets = axtest_metadata.get("target_triples")
    target_source = "axtest target_triples"
    if declared_targets is None:
        docs_metadata = package_metadata.get("docs") or {}
        if not isinstance(docs_metadata, dict):
            raise ImpactError(f"invalid docs metadata for `{package['name']}`")
        rustdoc_metadata = docs_metadata.get("rs") or {}
        if not isinstance(rustdoc_metadata, dict):
            raise ImpactError(f"invalid docs.rs metadata for `{package['name']}`")
        if "targets" not in rustdoc_metadata:
            return {"x86_64"}
        declared_targets = rustdoc_metadata["targets"]
        target_source = "docs.rs targets"
    if not isinstance(declared_targets, list) or any(
        not isinstance(target, str) for target in declared_targets
    ):
        raise ImpactError(f"invalid {target_source} for `{package['name']}`")
    target_to_arch = {target: arch for arch, target in ARCH_TARGETS.items()}
    supported_arches = {
        target_to_arch[target]
        for target in declared_targets
        if target in target_to_arch
    }
    if not supported_arches:
        raise ImpactError(
            f"package `{package['name']}` has no supported bare-metal axtest target"
        )
    return supported_arches


def _is_known_input_path(path: Path, app_inputs: AppInputs) -> bool:
    return (
        test_suite_os(path) is not None
        or bool(_known_input_selections(path, app_inputs))
    )


def _is_declared_package_path(path: Path, package_roots: tuple[Path, ...]) -> bool:
    return any(_is_prefix(path, root) for root in package_roots)


def test_suite_os(path: Path) -> str | None:
    for prefix, os_name in TEST_SUITE_PATHS:
        if _is_prefix(path, prefix):
            return os_name
    return None


def _known_input_selections(path: Path, app_inputs: AppInputs) -> set[str]:
    if _is_prefix(path, Path("tools/containers/starry")):
        arches = {path.stem} if path.stem in ARCH_TARGETS else ARCH_TARGETS
        return {f"starry:qemu:{arch}" for arch in arches}

    owners = {route for prefix, route in app_inputs if _is_prefix(path, prefix)}
    if owners:
        return owners

    if not path.is_relative_to(BOARD_ROOT):
        return set()

    # A shared firmware or hardware file can affect every system on the board.
    parts = path.relative_to(BOARD_ROOT).parts
    if len(parts) < 2:
        return set()
    board, owner = parts[:2]
    systems = (owner,) if owner in OS_ROOT_PACKAGES else OS_ROOT_PACKAGES
    if board.startswith("qemu-"):
        arch = board.removeprefix("qemu-")
        if arch in ARCH_TARGETS:
            return {f"{os_name}:qemu:{arch}" for os_name in systems}
        return {f"{os_name}:all" for os_name in systems}
    return {f"{os_name}:board:{board}" for os_name in systems}


def _input_selection_targets(selection: str) -> set[str]:
    os_name, _, detail = selection.partition(":")
    if os_name not in OS_ROOT_PACKAGES:
        return set()
    _, _, value = detail.partition(":")
    if value in ARCH_TARGETS:
        return {f"{os_name}:{value}"}
    arches = _arch_hints(Path(value))
    if arches:
        return {f"{os_name}:{arch}" for arch in arches}
    return {f"{os_name}:{arch}" for arch in ARCH_TARGETS}


def _arch_hints(path: Path) -> set[str]:
    rendered = path.as_posix().casefold()
    hints = set()
    for arch, target in ARCH_TARGETS.items():
        aliases = {arch.casefold(), target.casefold()}
        if any(
            re.search(rf"(^|[^a-z0-9]){re.escape(alias)}([^a-z0-9]|$)", rendered)
            for alias in aliases
        ):
            hints.add(arch)
    if "riscv64gc" in rendered:
        hints.add("riscv64")
    for arch, aliases in ARCH_PATH_ALIASES.items():
        if any(alias in rendered for alias in aliases):
            hints.add(arch)
    return hints


def _normalize_relative_path(path: Path) -> Path:
    if path.is_absolute():
        raise ImpactError(f"absolute changed path is not allowed: {path}")
    normalized = Path()
    for component in path.parts:
        if component in ("", "."):
            continue
        if component == "..":
            raise ImpactError(f"parent traversal is not allowed: {path}")
        normalized /= component
    if not normalized.parts:
        raise ImpactError("empty changed path is not allowed")
    return normalized


def _is_prefix(path: Path, prefix: Path) -> bool:
    return path == prefix or prefix in path.parents


def _target_sort_key(target: str) -> tuple[int, int, str]:
    os_name, _, arch = target.partition(":")
    return (
        list(OS_ROOT_PACKAGES).index(os_name) if os_name in OS_ROOT_PACKAGES else 999,
        list(ARCH_TARGETS).index(arch) if arch in ARCH_TARGETS else 999,
        target,
    )


def _sorted_path_strings(paths: Iterable[Path | str]) -> tuple[str, ...]:
    return tuple(sorted({Path(path).as_posix() for path in paths}))


def _render_values(values: Sequence[str]) -> str:
    if not values:
        return "none"
    return ", ".join(
        f"`{value.replace('`', '').replace(chr(10), ' ')}`" for value in values
    )
