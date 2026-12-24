#!/usr/bin/env python3
"""Verify cross-file CI invariants that unit tests cannot observe alone.

Specifically:
1. Every top-level workspace source root in Cargo.toml is covered by `ci.yml`
   `pull_request.paths`, and `!**/*.md` stays last.
2. Shared Starry smoke/benchmark payload directories stay byte-identical.
3. Fork pull requests cannot route onto non-board or Wi-Fi-secret self-hosted
   runners in `reusable-check-matrix.yml`, and public container images avoid
   injecting registry login credentials.
4. `benchmarks.yml` `benchmark-updates` depends on every performance producer.
5. Registration-only performance producers run and report, but never gate the
   history updates job.
"""

from pathlib import Path
import re
import sys

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
WORKSPACE_MANIFEST = WORKSPACE_ROOT / "Cargo.toml"
CI_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/ci.yml"
REUSABLE_MATRIX_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/reusable-check-matrix.yml"
BENCHMARKS_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/benchmarks.yml"
# Performance jobs that run and report in `benchmarks.yml` but publish no
# history increment. `benchmark-updates` must not wait on them.
REGISTRATION_ONLY_BENCHMARK_JOBS = frozenset({"arceos_performance"})


def main() -> int:
    errors: list[str] = []

    for workflow in (CI_WORKFLOW, REUSABLE_MATRIX_WORKFLOW, BENCHMARKS_WORKFLOW):
        if not workflow.is_file():
            errors.append(f"missing workflow: {workflow.relative_to(WORKSPACE_ROOT)}")
    if errors:
        return report(errors)

    ci_text = CI_WORKFLOW.read_text(encoding="utf-8")
    reusable_text = REUSABLE_MATRIX_WORKFLOW.read_text(encoding="utf-8")
    benchmarks_text = BENCHMARKS_WORKFLOW.read_text(encoding="utf-8")

    # 1. Workspace source roots vs ci.yml pull_request.paths
    pr_paths = list_items_in_order(mapping_block(ci_text, "pull_request", 2), "paths", 4)
    if not pr_paths or pr_paths[-1] != "!**/*.md":
        errors.append("ci.yml pull_request.paths must end with '!**/*.md'")
    for source_root in sorted(workspace_source_roots()):
        expected = f"{source_root}/**"
        if expected not in pr_paths:
            errors.append(
                f"ci.yml pull_request.paths is missing workspace root '{expected}'"
            )

    # 2. Shared Starry smoke/benchmark payloads stay byte-identical
    errors.extend(check_mirrored_payload_consistency(WORKSPACE_ROOT))

    # 3. Fork PR runner security boundary and public GHCR credentials
    reusable_run = mapping_block(reusable_text, "run", 2)
    require_contains(
        errors,
        reusable_run,
        "github.event.pull_request.head.repo.full_name != github.repository",
        "reusable-check-matrix must detect fork pull requests before selecting self-hosted runners",
    )
    require_contains(
        errors,
        reusable_run,
        "matrix.allow_fork_pull_request",
        "reusable-check-matrix must require allow_fork_pull_request for fork board opt-in",
    )
    require_contains(
        errors,
        reusable_run,
        "!matrix.wifi_secrets",
        "reusable-check-matrix must block fork pull requests from Wi-Fi secret checks",
    )
    credentials = mapping_block(reusable_run, "credentials", 6)
    require_contains(
        errors,
        credentials,
        "username: anonymous",
        "reusable-check-matrix must set anonymous container username to skip GHCR login",
    )
    if "password:" in credentials:
        errors.append(
            "reusable-check-matrix container credentials must omit password for public GHCR images"
        )

    # 4. benchmarks.yml updates job depends on every history performance producer
    updates_job = mapping_block(benchmarks_text, "benchmark-updates", 2)
    updates_needs = set(list_items_in_order(updates_job, "needs", 4))
    for required_producer in (
        "plan",
        "axvisor_performance",
        "starry_performance",
        "starry_board_performance",
    ):
        if required_producer not in updates_needs:
            errors.append(
                f"benchmarks.yml benchmark-updates must depend on '{required_producer}'"
            )

    # 5. Registration-only producers report in the result job without gating
    # the history updates job.
    result_job = mapping_block(benchmarks_text, "result", 2)
    result_needs = set(list_items_in_order(result_job, "needs", 4))
    for job_id in sorted(REGISTRATION_ONLY_BENCHMARK_JOBS):
        job = mapping_block(benchmarks_text, job_id, 2)
        if not job:
            errors.append(f"benchmarks.yml is missing the '{job_id}' job")
        else:
            require_contains(
                errors,
                job,
                f"${{{{ needs.plan.outputs.{job_id}_matrix }}}}",
                f"benchmarks.yml '{job_id}' must consume its own performance matrix",
            )
        if job_id not in result_needs:
            errors.append(f"benchmarks.yml result must depend on '{job_id}'")
        if job_id in updates_needs or f"needs.{job_id}.result" in updates_job:
            errors.append(
                f"benchmarks.yml benchmark-updates must not gate history updates on '{job_id}'"
            )

    return report(errors)


def workspace_source_roots() -> set[str]:
    manifest = WORKSPACE_MANIFEST.read_text(encoding="utf-8")
    members = manifest.split("members = [", maxsplit=1)[1].split("]", maxsplit=1)[0]
    package_paths = re.findall(r'^\s+"([^"]+)",?$', members, flags=re.MULTILINE)
    package_paths.extend(re.findall(r'\bpath\s*=\s*"([^"]+)"', manifest))
    return {Path(package_path).parts[0] for package_path in package_paths}


def check_mirrored_payload_consistency(workspace_root: Path) -> list[str]:
    """Check every shared Starry smoke/benchmark payload without a case list."""
    smoke_root = workspace_root / "apps/starry"
    benchmark_root = workspace_root / "benchmarks/starry"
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
            or is_build_file(relative)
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
        smoke_files = {
            path.relative_to(smoke_dir)
            for path in smoke_dir.rglob("*")
            if path.is_file() and not is_variant_file(path.relative_to(smoke_dir))
        }
        benchmark_files = {
            path.relative_to(benchmark_dir)
            for path in benchmark_dir.rglob("*")
            if path.is_file() and not is_variant_file(path.relative_to(benchmark_dir))
        }
        for relative in sorted(smoke_files | benchmark_files):
            smoke_path = smoke_dir / relative
            benchmark_path = benchmark_dir / relative
            if not smoke_path.is_file():
                errors.append(
                    "missing mirrored benchmark payload file: "
                    f"{smoke_path.relative_to(workspace_root).as_posix()}"
                )
                continue
            if not benchmark_path.is_file():
                errors.append(
                    "missing mirrored benchmark payload file: "
                    f"{benchmark_path.relative_to(workspace_root).as_posix()}"
                )
                continue
            if smoke_path.read_bytes() != benchmark_path.read_bytes():
                errors.append(
                    "mirrored benchmark payload files must remain byte-identical: "
                    f"{smoke_path.relative_to(workspace_root).as_posix()} and "
                    f"{benchmark_path.relative_to(workspace_root).as_posix()} differ"
                )
        smoke_build_files = {
            path.relative_to(smoke_dir)
            for path in smoke_dir.rglob("*")
            if path.is_file() and is_build_file(path.relative_to(smoke_dir))
        }
        benchmark_build_files = {
            path.relative_to(benchmark_dir)
            for path in benchmark_dir.rglob("*")
            if path.is_file() and is_build_file(path.relative_to(benchmark_dir))
        }
        shared_qemu_arches = qemu_arches(smoke_dir) & qemu_arches(benchmark_dir)
        for relative in sorted(
            smoke_build_files ^ benchmark_build_files,
            key=lambda path: path.as_posix(),
        ):
            if build_arch(relative) not in shared_qemu_arches:
                continue
            present_path = (
                smoke_dir / relative
                if relative in smoke_build_files
                else benchmark_dir / relative
            )
            errors.append(
                "missing mirrored benchmark payload file: "
                f"{present_path.relative_to(workspace_root).as_posix()}"
            )
        for relative in sorted(smoke_build_files & benchmark_build_files):
            smoke_path = smoke_dir / relative
            benchmark_path = benchmark_dir / relative
            if smoke_path.read_bytes() != benchmark_path.read_bytes():
                errors.append(
                    "mirrored benchmark build files must remain byte-identical: "
                    f"{smoke_path.relative_to(workspace_root).as_posix()} and "
                    f"{benchmark_path.relative_to(workspace_root).as_posix()} differ"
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


def named_step_block(text: str, name: str) -> str:
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if line.strip() != f"- name: {name}":
            continue
        indent = len(line) - len(line.lstrip())
        block = [line]
        for nested_line in lines[index + 1 :]:
            nested_indent = len(nested_line) - len(nested_line.lstrip())
            if nested_line and nested_indent <= indent:
                break
            block.append(nested_line)
        return "\n".join(block)
    return ""


def require_contains(errors: list[str], text: str, fragment: str, message: str) -> None:
    if fragment not in text:
        errors.append(message)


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
