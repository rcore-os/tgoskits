"""Local verification run lifecycle, shared by the two package checkers."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Iterator
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

from _verification_manifest import (
    KANI_TOOLCHAIN, TARGET, VERUS_TOOLCHAIN, CheckError, PackageRequirements,
    cargo_configuration, load_requirements,
)

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
TIMEOUT = 3600


def rust_sources(package_root: Path) -> Iterator[Path]:
    """Unlike rglob, do not silently skip an inaccessible source subtree."""
    def walk(directory: Path) -> Iterator[Path]:
        for path in sorted(directory.iterdir()):
            if path.is_symlink():
                raise CheckError("incomplete", f"cannot audit linked source: {path}")
            if path.is_dir():
                yield from walk(path)
            elif path.suffix == ".rs":
                yield path

    yield from walk(package_root / "src")


def source_snapshot(root: Path) -> dict:
    """HEAD identifies unchanged inputs, content hashes distinguish dirty worktrees.

    Include changes outside the selected crate: Cargo path dependencies, workspace
    settings, lockfile, checker and proof declarations can all affect the result.
    """
    def git(*args: str) -> bytes:
        result = subprocess.run(["git", *args], cwd=root, capture_output=True, timeout=30)
        if result.returncode:
            raise CheckError("incomplete", f"cannot identify source: {os.fsdecode(result.stderr).strip()}")
        return result.stdout

    top, _, revision = git("rev-parse", "--show-toplevel", "HEAD").strip().partition(b"\n")
    if Path(os.fsdecode(top)) != root or not re.fullmatch(rb"[0-9a-f]{40}|[0-9a-f]{64}", revision):
        raise CheckError("incomplete", "cannot establish workspace root and source revision")
    index = git("ls-files", "-v", "-z")
    special = []
    for entry in index.split(b"\0"):
        if not entry:
            continue
        flag, _, name = entry.partition(b" ")
        if flag in {b"S", b"s", b"h"}:
            special.append(os.fsdecode(name))
    if special:
        raise CheckError(
            "incomplete",
            "cannot verify a worktree with assume-unchanged or skip-worktree paths: "
            + ", ".join(sorted(special)),
        )
    status = git("status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=all",
                 "--ignore-submodules=none")
    paths = {os.fsdecode(entry[3:]) for entry in status.split(b"\0") if entry}
    # Local Cargo overrides can be ignored by Git but still change compilation.
    paths.update(os.fsdecode(p) for p in git("ls-files", "-z", "--others", "--", ".cargo/config", ".cargo/*.toml").split(b"\0") if p)
    changes = {}
    for name in sorted(paths):
        path = root / name
        if path.is_symlink():
            changes[name] = {"symlink": os.readlink(path)}
        elif path.is_dir():
            # Git lists a changed gitlink once, not its modified files. HEAD
            # alone would merge distinct dirty states of the same submodule.
            changes[name] = {"submodule": source_snapshot(path)}
        else:
            try:
                with path.open("rb") as stream:
                    changes[name] = {"sha256": hashlib.file_digest(stream, "sha256").hexdigest(),
                                     "mode": os.fstat(stream.fileno()).st_mode}
            except FileNotFoundError:
                changes[name] = {"deleted": True}
    return {"revision": revision.decode(), "dirty": bool(changes), "changes": changes}


def unique_fields(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    """Duplicate JSON keys can silently overwrite a failed check or proof."""
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate field in verification JSON")
    return result


@dataclass
class Run:
    root: Path
    req: PackageRequirements
    directory: Path
    env: dict[str, str]
    details: dict[str, Any] = field(default_factory=dict)

    def execute(self, command: list[str]) -> subprocess.CompletedProcess[str]:
        """Keep partial diagnostics on timeout and terminate the whole solver group."""
        self.details["command"] = command
        stdout = self.directory / "stdout.log"
        stderr = self.directory / "stderr.log"
        with stdout.open("wb") as out, stderr.open("wb") as err, subprocess.Popen(
            command, cwd=self.root, env=self.env, stdout=out, stderr=err, start_new_session=True
        ) as proc:
            try:
                self.details["exit_status"] = proc.wait(timeout=TIMEOUT)
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGKILL)
        return subprocess.CompletedProcess(
            command, proc.returncode, stdout.read_text(encoding="utf-8"), stderr.read_text(encoding="utf-8")
        )


def complete_proof_set(req: PackageRequirements, reports: list[dict]) -> bool:
    """A per-tool success must not be mistaken for a complete multi-tool result."""
    if not reports or len(reports) != len(req.tools) or {r.get("tool") for r in reports} != req.tools:
        return False
    source = reports[0].get("source")
    if not isinstance(source, dict) or not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", source.get("revision", "")):
        return False
    changes = source.get("changes")
    if not isinstance(changes, dict) or source.get("dirty") is not bool(changes):
        return False
    return all(r.get("package") == req.package and r.get("ok") is True and r.get("source") == source
               for r in reports)


def _run(root: Path, tool: str, package: str, directory: Path, verify: Callable) -> dict:
    started = time.monotonic()
    findings = []
    report = {"package": package, "tool": tool, "findings": findings}
    try:
        report["source"] = source_snapshot(root)
        req = load_requirements(root, package, tool)
        entries = req.harnesses if tool == "kani" else req.properties
        report["requirements"] = [asdict(item) for item in entries]
        report["required_tools"] = sorted(req.tools)
        if tool == "verus":
            report["excluded"] = req.exclusions
        toolchain = KANI_TOOLCHAIN if tool == "kani" else VERUS_TOOLCHAIN
        env = dict(os.environ, RUSTUP_TOOLCHAIN=f"{toolchain}-{TARGET}", CARGO_BUILD_TARGET=TARGET)
        run = Run(root, req, directory, env)
        report["observed"] = run.details
        run.details.update(cargo_configuration(root, env, req, tool))
        # Cargo can reuse a fresh artifact without invoking the verifier. Never
        # let a cached build supply evidence for a new local run.
        build = Path(env.get("CARGO_TARGET_DIR", root / "target"))
        if not build.is_absolute():
            build = root / build
        build.mkdir(parents=True, exist_ok=True)
        try:
            with tempfile.TemporaryDirectory(prefix=f"{tool}-", dir=build) as target:
                run.env["CARGO_TARGET_DIR"] = target
                findings.extend(verify(run))
        finally:
            after = source_snapshot(root)
            if after != report["source"]:
                report["source_after"] = after
                findings.append(("stale", "verification inputs changed during this run"))
        if run.details.get("exit_status") != 0 and not findings:
            findings.append(("incomplete", f"{tool} did not exit successfully"))
    except CheckError as exc:
        findings.append((exc.category, str(exc)))
    except subprocess.TimeoutExpired as exc:
        findings.append(("incomplete", f"{exc.cmd} timed out after {exc.timeout}s"))
    except (OSError, UnicodeError) as exc:
        findings.append(("incomplete", f"cannot obtain verification evidence: {exc}"))
    report["elapsed_seconds"] = round(time.monotonic() - started, 3)
    report["ok"] = not findings
    report["required_tools_complete"] = report["ok"] and complete_proof_set(req, [report])
    return report


def _print_report(report: dict, directory: Path) -> None:
    ok = report["ok"]
    stream = sys.stdout if ok else sys.stderr
    marker = report["tool"].upper() + "_CHECK_"
    findings = report["findings"]
    status = "PASSED"
    if not ok:
        # One insufficient unwind can generate hundreds of dependent unknowns.
        # Keep the full set on disk and prioritize concrete failure causes here.
        priority = ("counterexample", "incomplete", "unproved", "trust", "stale", "invalid", "missing", "tool-missing")
        causes = dict.fromkeys(findings)
        ranked = sorted(causes, key=lambda item: priority.index(item[0]))
        status = f"FAILED [{ranked[0][0]}]"
    print(f"{marker}{status} package={report['package']}", file=stream)
    print(f"  evidence: {directory} ({report['elapsed_seconds']:.3f}s)", file=stream)
    if source := report.get("source"):
        print(f"  source: {source['revision']} ({'dirty' if source['dirty'] else 'clean'})", file=stream)
    if not ok:
        for category, message in ranked:
            print(f"  {category}: {message}", file=stream)
        if len(ranked) != len(findings):
            print(f"  {len(findings) - len(ranked)} repeated findings retained in report.json", file=stream)
        return
    observed = report["observed"]
    print(f"  target: {observed['target']} ({observed['pointer_width']}-bit usize), features: {observed['features']}")
    for key in ("command", "tools", "verus", "z3", "vstd", "trust_items", "exclusion_sites"):
        if key in observed:
            print(f"  {key}: {observed[key]}")
    for entry in report["requirements"]:
        print(f"  {entry['name']}: {entry['method']}; domain: {entry['domain']}; assumptions: {entry['assumptions']}")
    for item in observed.get("harness_specs", []):
        print(f"    {item['name']}: {item['status']}; source unwind={item.get('unwind')}, "
              f"assertions={len(item['assertion_ids'])}, covers={item['covers']}")
    for item in observed.get("properties", []):
        print(f"    {item['name']}: {item['status']}; production={item['production']}, proofs={item['proof_entries']}")
    if not report["required_tools_complete"]:
        print("  single-tool result only; complete set requires same-source results for:", *report["required_tools"])


def run_check(tool: str, verify: Callable[[Run], list[tuple[str, str]]], argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=f"Verify one package's reviewed {tool} obligations locally.")
    parser.add_argument("-p", "--package", action="append", required=True)
    packages = parser.parse_args(argv).package
    if len(packages) != 1:
        parser.error("select exactly one package")
    package = packages[0]
    # Keep evidence on the mounted workspace, even with a temporary CARGO_TARGET_DIR.
    base = WORKSPACE_ROOT / "target/formal-verification" / tool
    try:
        base.mkdir(parents=True, exist_ok=True)
        directory = Path(tempfile.mkdtemp(prefix=re.sub(r"[^\w-]", "_", package) + "-", dir=base))
        report = _run(WORKSPACE_ROOT, tool, package, directory, verify)
        pending = directory / "report.json.tmp"
        pending.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        pending.replace(directory / "report.json")
    except OSError as exc:
        print(f"{tool.upper()}_CHECK_FAILED [incomplete] package={package}: cannot save evidence: {exc}", file=sys.stderr)
        return 1
    _print_report(report, directory)
    return 0 if report["ok"] else 1
