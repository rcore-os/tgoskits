#!/usr/bin/env python3
"""Validate Jenkins suite ownership and mirrored StarryOS payloads."""

from pathlib import Path
import sys

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]


def main() -> int:
    sys.path.insert(0, str(WORKSPACE_ROOT / "scripts/jenkins/planning"))
    from ci_suite import validate_suite_catalog
    from matrix import CATALOGS, catalog
    from routing import route_checks

    errors = check_mirrored_payload_consistency(WORKSPACE_ROOT)
    for mode in CATALOGS:
        checks = catalog(mode, workspace=WORKSPACE_ROOT)
        if mode == "main":
            checks, _, _ = route_checks(WORKSPACE_ROOT, checks)
        validate_suite_catalog(WORKSPACE_ROOT, checks)
    return report(errors)


def check_mirrored_payload_consistency(workspace_root: Path) -> list[str]:
    """Check every shared Starry smoke/benchmark payload without a case list."""
    smoke_root = workspace_root / "apps/starry"
    benchmark_root = workspace_root / "tests/benchmarks/starry"
    errors: list[str] = []
    if not smoke_root.is_dir():
        errors.append(
            f"missing mirrored payload root: {smoke_root.relative_to(workspace_root)}"
        )
    if not benchmark_root.is_dir():
        errors.append(
            f"missing mirrored payload root: {benchmark_root.relative_to(workspace_root)}"
        )
    if errors:
        return errors

    def is_build_file(relative: Path) -> bool:
        return relative.name.startswith("build-") and relative.suffix == ".toml"

    def build_arch(relative: Path) -> str:
        return relative.name.removeprefix("build-").split("-", 1)[0].removesuffix("gc")

    def qemu_arches(directory: Path) -> set[str]:
        arches = set()
        for path in directory.rglob("qemu-*.toml"):
            stem = path.stem.removeprefix("qemu-")
            if stem.endswith("-benchmark"):
                stem = stem.removesuffix("-benchmark")
            arches.add(stem.split("-", 1)[0].removesuffix("gc"))
        return arches

    def is_variant_file(relative: Path) -> bool:
        return (
            relative.name == "README.md"
            or relative.name.startswith("RESULTS-")
            or (relative.name.startswith("qemu-") and relative.suffix == ".toml")
        )

    smoke_dirs = {
        path.relative_to(smoke_root) for path in smoke_root.rglob("*") if path.is_dir()
    }
    benchmark_dirs = {
        path.relative_to(benchmark_root)
        for path in benchmark_root.rglob("*")
        if path.is_dir()
    }
    shared_dirs = sorted(
        smoke_dirs & benchmark_dirs, key=lambda path: len(path.parts), reverse=True
    )
    leaf_shared_dirs: list[Path] = []
    for shared_dir in shared_dirs:
        if any(shared_dir in selected.parents for selected in leaf_shared_dirs):
            continue
        leaf_shared_dirs.append(shared_dir)

    for shared_dir in leaf_shared_dirs:
        smoke_dir = smoke_root / shared_dir
        benchmark_dir = benchmark_root / shared_dir
        shared_qemu_arches = qemu_arches(smoke_dir) & qemu_arches(benchmark_dir)
        # Include broken links so deleting a source cannot hide both sides.
        files = {
            path.relative_to(directory)
            for directory in (smoke_dir, benchmark_dir)
            for path in directory.rglob("*")
            if path.is_file() or path.is_symlink()
        }
        for relative in sorted(files):
            smoke_path = smoke_dir / relative
            benchmark_path = benchmark_dir / relative
            if is_build_file(relative):
                if build_arch(relative) not in shared_qemu_arches and not (
                    smoke_path.is_file() and benchmark_path.is_file()
                ):
                    continue
            elif is_variant_file(relative):
                continue
            if not benchmark_path.is_file() or not smoke_path.is_file():
                missing = benchmark_path if not benchmark_path.is_file() else smoke_path
                errors.append(
                    "missing mirrored benchmark payload file: "
                    f"{missing.relative_to(workspace_root).as_posix()}"
                )
            elif (
                benchmark_path.is_symlink()
                or not smoke_path.is_symlink()
                or smoke_path.readlink().is_absolute()
                or not smoke_path.samefile(benchmark_path)
            ):
                errors.append(
                    f"{smoke_path.relative_to(workspace_root)} must link to "
                    f"{benchmark_path.relative_to(workspace_root)} using a relative path"
                )
    return errors


def mapping_block(text: str, key: str, indent: int) -> str:
    marker = f"{' ' * indent}{key}:"
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if line != marker:
            continue
        block = []
        for nested_line in lines[index + 1 :]:
            if nested_line and len(nested_line) - len(nested_line.lstrip()) <= indent:
                break
            block.append(nested_line)
        return "\n".join(block)
    return ""


def list_items_in_order(text: str, key: str, indent: int) -> list[str]:
    return [
        line.strip()[2:].strip().strip('"')
        for line in mapping_block(text, key, indent).splitlines()
        if line.strip().startswith("- ")
    ]


def report(errors: list[str]) -> int:
    if not errors:
        print("CI routing checks passed")
        return 0
    print("CI routing checks failed:", file=sys.stderr)
    for error in errors:
        print(f"  - {error}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
