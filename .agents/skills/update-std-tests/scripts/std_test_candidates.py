#!/usr/bin/env python3

import argparse
import json
import subprocess
import sys
import tomllib
from pathlib import Path

PROFILE_KEY = "std_test_profiles"
DEFAULT_PROFILE = '[[package.metadata.axbuild.std_test_profiles]]\nname = "default"\n'

EXCLUDED_PACKAGE_NAMES = {
    "arm_vcpu": "host-incompatible architecture-specific package",
    "riscv_vcpu": "host-incompatible architecture-specific package",
    "axvisor": "bare-metal application package",
}


def main() -> int:
    args = build_parser().parse_args()
    try:
        return args.handler(args)
    except (OSError, RuntimeError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Audit and update std test admissions in workspace package manifests."
    )
    commands = parser.add_subparsers(dest="command", required=True)

    audit = commands.add_parser("audit", help="Inventory admissions and unverified candidates")
    audit.add_argument("--repo-root", default=".", help="Repository root (default: current directory)")
    audit.add_argument("--format", choices=["json", "markdown"], default="markdown")
    audit.set_defaults(handler=handle_audit)

    apply = commands.add_parser("apply", help="Add explicit default profiles to confirmed packages")
    apply.add_argument("--repo-root", default=".", help="Repository root (default: current directory)")
    apply.add_argument("--packages", nargs="+", required=True, help="Confirmed default-profile packages")
    apply.add_argument("--dry-run", action="store_true", help="Show selected manifests without writing")
    apply.set_defaults(handler=handle_apply)
    return parser


def handle_audit(args: argparse.Namespace) -> int:
    root = Path(args.repo_root).resolve()
    audit = build_audit(root)
    if args.format == "json":
        print(json.dumps(audit, indent=2, ensure_ascii=False))
    else:
        print(render_markdown(audit))
    return 0


def build_audit(root: Path) -> dict:
    audit = {
        "repo_root": str(root),
        "admitted_packages": [],
        "unverified_candidates": [],
        "excluded_candidates": [],
    }
    for package in workspace_packages(root):
        axbuild = package_axbuild(package)
        kind = classify_target_kind(package)
        record = {
            "name": package["name"],
            "manifest_path": str(Path(package["manifest_path"]).relative_to(root)),
            "target_kind": kind,
        }
        if PROFILE_KEY in axbuild:
            audit["admitted_packages"].append({**record, "profiles": axbuild[PROFILE_KEY]})
        elif reason := default_profile_exclusion(package, kind):
            audit["excluded_candidates"].append({**record, "reason": reason})
        else:
            audit["unverified_candidates"].append(record)
    return audit


def render_markdown(audit: dict) -> str:
    lines = ["# Std Test Audit", "", "Metadata only; no host tests were run.", ""]
    for key, title in (
        ("admitted_packages", "Admitted packages"),
        ("unverified_candidates", "Unverified default-profile candidates"),
        ("excluded_candidates", "Excluded from default-profile suggestions"),
    ):
        records = audit[key]
        lines.extend([f"## {title} ({len(records)})", ""])
        for record in records:
            row = "- `{name}` ({target_kind}) - `{manifest_path}`".format(**record)
            if "profiles" in record:
                row += f" - {len(record['profiles'])} profile(s)"
            if "reason" in record:
                row += f" - {record['reason']}"
            lines.append(row)
        lines.append("")
    return "\n".join(lines).rstrip()


def handle_apply(args: argparse.Namespace) -> int:
    root = Path(args.repo_root).resolve()
    packages = {package["name"]: package for package in workspace_packages(root)}
    requested = list(dict.fromkeys(args.packages))
    unknown = [name for name in requested if name not in packages]
    if unknown:
        raise ValueError(f"unknown workspace packages: {', '.join(unknown)}")

    updates = []
    for name in requested:
        package = packages[name]
        if PROFILE_KEY in package_axbuild(package):
            print(f"already admitted: {name}")
            continue
        if reason := default_profile_exclusion(package, classify_target_kind(package)):
            raise ValueError(f"cannot add a default profile to `{name}`: {reason}")
        path = Path(package["manifest_path"])
        updates.append((name, path, append_default_profile(path)))

    for name, path, updated in updates:
        if not args.dry_run:
            path.write_bytes(updated)
        action = "would admit" if args.dry_run else "admitted"
        print(f"{action}: {name} ({path.relative_to(root)})")
    if not updates:
        print("no new packages selected")
    return 0


def append_default_profile(path: Path) -> bytes:
    contents = path.read_bytes()
    original = tomllib.loads(contents.decode("utf-8"))
    metadata = original["package"].setdefault("metadata", {}).setdefault("axbuild", {})
    if PROFILE_KEY in metadata:
        raise ValueError(f"already declares {PROFILE_KEY}: {path}")

    newline = b"\r\n" if b"\r\n" in contents else b"\n"
    profile = DEFAULT_PROFILE.encode().replace(b"\n", newline)
    updated = contents.rstrip(b"\r\n") + newline * 2 + profile
    metadata[PROFILE_KEY] = [{"name": "default"}]
    if tomllib.loads(updated.decode("utf-8")) != original:
        raise ValueError(f"default profile edit would alter other manifest data: {path}")
    return updated


def workspace_packages(root: Path) -> list[dict]:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or "cargo metadata failed")
    metadata = json.loads(result.stdout)
    packages = {package["id"]: package for package in metadata["packages"]}
    return sorted(
        (packages[package_id] for package_id in metadata["workspace_members"]),
        key=lambda package: package["name"],
    )


def package_axbuild(package: dict) -> dict:
    axbuild = (package.get("metadata") or {}).get("axbuild", {})
    if not isinstance(axbuild, dict):
        raise ValueError(f"{package['manifest_path']}: axbuild metadata must be a table")
    if "std_test_features" in axbuild:
        raise ValueError(f"{package['manifest_path']}: std_test_features is obsolete; use {PROFILE_KEY}")
    if PROFILE_KEY in axbuild and (
        not isinstance(axbuild[PROFILE_KEY], list) or not axbuild[PROFILE_KEY]
    ):
        raise ValueError(f"{package['manifest_path']}: {PROFILE_KEY} must be a nonempty list")
    return axbuild


def classify_target_kind(package: dict) -> str:
    kinds = {
        kind
        for target in package["targets"]
        for kind in target["kind"]
        if kind not in {"custom-build", "bench", "test", "example"}
    }
    if "lib" in kinds:
        return "lib"
    if "bin" in kinds and "staticlib" not in kinds:
        return "bin-only"
    if "staticlib" in kinds and "bin" not in kinds:
        return "staticlib-only"
    return "+".join(sorted(kinds)) or "unknown"


def default_profile_exclusion(package: dict, kind: str) -> str | None:
    if package["name"] in EXCLUDED_PACKAGE_NAMES:
        return EXCLUDED_PACKAGE_NAMES[package["name"]]
    if kind not in {"lib", "bin-only"}:
        return f"unsupported target kind: {kind}"
    if "host-test" in package["features"]:
        return "requires explicit std profile validation"
    return None


if __name__ == "__main__":
    raise SystemExit(main())
