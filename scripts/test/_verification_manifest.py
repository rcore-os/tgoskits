"""Reviewed package declarations and their binding to the selected Cargo build."""

from __future__ import annotations

import json
import re
import runpy
import subprocess
from dataclasses import dataclass
from pathlib import Path

TARGET = "x86_64-unknown-linux-gnu"
VERUS_TOOLCHAIN = "1.100.1"
KANI_TOOLCHAIN = "nightly-2026-08-21"
VSTD_VERSION = "0.0.0-2026-12-20-0236"
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"


class CheckError(Exception):
    def __init__(self, category: str, message: str):
        super().__init__(message)
        self.category = category


@dataclass(frozen=True)
class HarnessRequirement:
    name: str
    domain: str
    assumptions: str
    unwind: int | None = None
    covers: tuple[str, ...] = ()
    method: str = "Kani/CBMC bounded model checking"


@dataclass(frozen=True)
class PropertyRequirement:
    name: str
    proof_note: str
    production_functions: tuple[str, ...]
    proof_entries: tuple[str, ...]
    domain: str
    assumptions: str
    method: str = "Verus SMT proof (--no-cheating)"


@dataclass(frozen=True)
class PackageRequirements:
    package: str
    crate_name: str
    source_root: str
    harnesses: tuple[HarnessRequirement, ...] = ()
    properties: tuple[PropertyRequirement, ...] = ()
    exclusions: tuple[str, ...] = ()
    solver: str = "cadical"

    @property
    def source_prefix(self) -> str:
        return f"{self.source_root}/src/"

    @property
    def tools(self) -> set[str]:
        return {name for name, entries in (("kani", self.harnesses), ("verus", self.properties)) if entries}


def _unique(values: tuple[str, ...], label: str) -> None:
    if not isinstance(values, tuple) or not all(isinstance(v, str) and v.strip() for v in values):
        raise CheckError("invalid", f"invalid {label}")
    if len(set(values)) != len(values):
        raise CheckError("invalid", f"duplicate {label}")


def _validate(req: PackageRequirements) -> None:
    for items, kind in ((req.harnesses, HarnessRequirement), (req.properties, PropertyRequirement)):
        if not isinstance(items, tuple) or not all(isinstance(item, kind) for item in items):
            raise CheckError("invalid", f"invalid {kind.__name__} declarations")
        _unique(tuple(item.name for item in items), kind.__name__ + " identifier")
        for item in items:
            if not all(isinstance(s, str) and s.strip() for s in (item.domain, item.assumptions, item.method)):
                raise CheckError("invalid", f"{item.name}: missing domain, assumptions or method")
    for harness in req.harnesses:
        _unique(harness.covers, f"cover in {harness.name}")
        if harness.unwind is not None and (type(harness.unwind) is not int or harness.unwind <= 0):
            raise CheckError("invalid", f"{harness.name}: invalid unwind bound")
    _unique(req.exclusions, "excluded function")
    for target in req.exclusions:
        parts = target.split("::")
        if len(parts) < 2 or parts[0] != req.crate_name or not all(part.isidentifier() for part in parts):
            raise CheckError("invalid", f"invalid excluded function path: {target}")
    for prop in req.properties:
        if not (prop.production_functions and prop.proof_entries and isinstance(prop.proof_note, str) and prop.proof_note.strip()):
            raise CheckError("invalid", f"{prop.name}: incomplete proof binding")
        _unique(prop.production_functions, f"production function in {prop.name}")
        _unique(prop.proof_entries, f"proof entry in {prop.name}")
        for name in (*prop.production_functions, *prop.proof_entries):
            if not name.startswith(req.crate_name + "::") or name in req.exclusions:
                raise CheckError("invalid", f"{prop.name}: unqualified, foreign or excluded target: {name}")


def load_requirements(root: Path, package: str, tool: str) -> PackageRequirements:
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_-]*", package):
        raise CheckError("invalid", f"invalid Cargo package name: {package!r}")
    directory = root / "scripts/test/verification"
    path = directory / (package.replace("-", "_") + ".py")
    if not path.is_file() or path.resolve() != path:
        raise CheckError("missing", f"no local proof manifest for {package!r}")
    # Repository code, not a plugin interface. Read only this declaration, without
    # importing a cached module or looking for an alternative package spelling.
    try:
        req = runpy.run_path(str(path)).get("PACKAGE")
    except (ImportError, NameError, SyntaxError, TypeError, ValueError) as exc:
        raise CheckError("invalid", f"cannot load {path.name}: {exc}") from exc
    if not isinstance(req, PackageRequirements) or req.package != package:
        raise CheckError("invalid", f"{path.name} does not declare package {package!r}")
    if not all(isinstance(s, str) and s.strip() for s in (req.crate_name, req.source_root, req.solver)):
        raise CheckError("invalid", f"{package}: missing crate, source root or solver")
    source = root / req.source_root
    if not source.is_relative_to(root) or source.resolve() != source or Path(req.source_root).is_absolute():
        raise CheckError("invalid", f"{package}: invalid source root {req.source_root!r}")
    _validate(req)
    if tool not in req.tools:
        raise CheckError("missing", f"{package}: no registered {tool} proof obligations")
    return req


def _cargo(root: Path, env: dict[str, str], *args: str) -> str:
    proc = subprocess.run(["cargo", *args], cwd=root, env=env, text=True, capture_output=True, timeout=120)
    if proc.returncode:
        raise CheckError("invalid", f"locked cargo {args[0]} failed: {proc.stderr.strip()}")
    return proc.stdout


def _vstd(metadata: dict, package_id: str, direct: list[str]) -> dict:
    # A similarly named package elsewhere in the lockfile is not evidence. Follow
    # the selected package's normal dependency edge, then check its actual build.
    edges = [dep["pkg"] for node in metadata["resolve"]["nodes"] if node["id"] == package_id
             for dep in node["deps"] if dep["name"] == "vstd"
             and any(kind["kind"] is None for kind in dep["dep_kinds"])]
    packages = [p for p in metadata["packages"] if p["id"] in edges and p["name"] == "vstd"]
    if len(edges) != 1 or len(packages) != 1:
        raise CheckError("invalid", "cannot resolve a unique direct vstd dependency")
    dep = packages[0]
    observed = {"version": dep["version"], "source": dep["source"]}
    if dep["version"] != VSTD_VERSION or dep["source"] != CRATES_IO:
        raise CheckError("invalid", f"vstd version/source mismatch: {observed}")
    rows = [row for row in direct if row.startswith("1|vstd ")]
    if rows != [f"1|vstd v{dep['version']}|alloc"]:
        raise CheckError("invalid", f"vstd must enable alloc only; resolved: {rows}")
    observed["features"] = rows[0].split("|")[2].split(",")
    return observed


def cargo_configuration(root: Path, env: dict[str, str], req: PackageRequirements, tool: str) -> dict:
    """Check workspace identity before passing a package name to the verifier."""
    args = ["metadata", "--locked", "--format-version=1", "--filter-platform", TARGET]
    if tool == "verus":
        args.extend(["--features", f"{req.package}/verus"])
    else:
        args.append("--no-deps")
    try:
        metadata = json.loads(_cargo(root, env, *args))
        members = [p for p in metadata["packages"] if p["name"] == req.package and p["id"] in metadata["workspace_members"]]
        if len(members) != 1 or Path(metadata["workspace_root"]) != root:
            raise CheckError("invalid", f"{req.package}: not a unique member of {root}")
        package = members[0]
        # Kani also reads flags outside its CLI. Do not report the default Cargo
        # resolution if metadata may have changed features, filters or bounds.
        if tool == "kani" and any((m or {}).get("kani") for m in (package.get("metadata"), metadata.get("metadata"))):
            raise CheckError("invalid", "unreviewed Kani metadata flags")
        source = root / req.source_root
        if Path(package["manifest_path"]) != source / "Cargo.toml" or not any(
            t["name"] == req.crate_name and {"lib", "rlib"}.intersection(t["kind"])
            and Path(t["src_path"]).resolve().is_relative_to(source / "src")
            for t in package["targets"]
        ):
            raise CheckError("invalid", f"{req.package}: crate name or source root does not match Cargo")
        # Metadata unifies features across workspace members. `tree -p` restricts
        # resolution to the requested package and excludes development dependencies.
        args = ["tree", "--locked", "-p", req.package, "--target", TARGET, "--edges", "normal,build",
                "--prefix", "depth", "--depth", "1", "--format", "|{p}|{f}", "--no-dedupe", "--color", "never"]
        if tool == "verus":
            args.extend(["--features", "verus"])
        rows = _cargo(root, env, *args).splitlines()
        prefix = f"0|{req.package} v{package['version']} ({source})|"
        if not rows or not rows[0].startswith(prefix):
            raise CheckError("invalid", f"cannot identify {req.package} in cargo tree: {rows[:1]}")
        features = rows[0].removeprefix(prefix)
        config = {"features": features.split(",") if features else [], "target": TARGET, "pointer_width": 64}
        if tool == "verus":
            if "verus" not in config["features"]:
                raise CheckError("invalid", "selected package did not enable verus")
            config["vstd"] = _vstd(metadata, package["id"], rows[1:])
        return config
    except (KeyError, TypeError, ValueError) as exc:
        raise CheckError("invalid", f"cannot determine Cargo configuration: {exc}") from exc
