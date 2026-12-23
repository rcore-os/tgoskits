#!/usr/bin/env python3
"""Run Kani once for a package and validate its pinned 0.68 JSON evidence."""

from __future__ import annotations

import datetime as dt
import json
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from _verification import WORKSPACE_ROOT, Run, run_check, rust_sources, unique_fields
from _verification_manifest import TARGET, CheckError, HarnessRequirement, PackageRequirements
from _verification_rust import mask_rust_literals_and_comments

KANI_VERSION = "0.68.0"
CBMC_VERSION = "6.11.0"
RUSTC_VERSION = "rustc 1.100.0-nightly (8925ea358 2026-08-20)"

PROPERTY_COUNT_FIELDS = (
    "passed",
    "failed",
    "unreachable",
    "undetermined",
    "solver_error",
    "satisfied",
    "unsatisfiable",
    "covered",
    "uncovered",
)
PROPERTY_STATUS_FIELDS = {
    "success": "passed",
    "failure": "failed",
    "unreachable": "unreachable",
    "undetermined": "undetermined",
    "unknown": "undetermined",
    "error": "solver_error",
    "satisfied": "satisfied",
    "unsatisfiable": "unsatisfiable",
    "covered": "covered",
    "uncovered": "uncovered",
}


@dataclass
class Evaluation:
    findings: list[tuple[str, str]] = field(default_factory=list)
    summary: dict[str, Any] = field(default_factory=dict)

    def add(self, category: str, message: str) -> None:
        self.findings.append((category, message))

    @property
    def ok(self) -> bool:
        return not self.findings


def _utc(value: Any) -> dt.datetime | None:
    match = re.fullmatch(
        r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,9}))?Z",
        value if isinstance(value, str) else "",
    )
    if match is None:
        return None
    parts = [int(part) for part in match.groups()[:6]]
    micro = int(((match.group(7) or "") + "000000")[:6])
    try:
        return dt.datetime(*parts, micro, tzinfo=dt.timezone.utc)
    except ValueError:
        return None


def _norm(value: Any) -> str:
    return value.strip().lower() if isinstance(value, str) else ""


def _failure_category(check: dict[str, Any]) -> tuple[str, str]:
    text = " ".join(str(check.get(k, "")) for k in ("category", "description"))
    low = text.lower()
    category = _norm(check.get("category"))
    status = _norm(check.get("status"))
    if category in {"unwind", "unwinding", "recursion"} or re.search(r"\bunwind(?:ing)? (?:assertion|bound)\b", low):
        return "incomplete", f"unwinding bound insufficient: {check.get('description', text)}"
    if any(word in low for word in ("timeout", "timed out", "out of memory")):
        return "incomplete", f"verification timed out or ran out of memory: {check.get('description', text)}"
    if any(
        marker in low
        for marker in ("unsupported", "not supported", "not currently supported", "missing definition")
    ):
        return "incomplete", f"unsupported or missing construct: {check.get('description', text)}"
    if category in {"undetermined", "unknown"} or status in {"undetermined", "unknown"}:
        return "unproved", f"proof obligation unresolved: {check.get('description', text)}"
    if category == "error" or status == "error":
        return "incomplete", f"check failed to run: {check.get('description', text)}"
    return "counterexample", f"{check.get('description') or text} ({check.get('function', '?')})"


def _expected_property_counts(checks: list[Any]) -> tuple[dict[str, int] | None, str | None]:
    counts = {field: 0 for field in PROPERTY_COUNT_FIELDS}
    for check in checks:
        if not isinstance(check, dict):
            return None, "malformed check entry"
        field = PROPERTY_STATUS_FIELDS.get(_norm(check.get("status")))
        if field is None:
            return None, f"unknown check status {check.get('status')!r}"
        counts[field] += 1
    counts["total_properties"] = len(checks)
    return counts, None


def _check_environment(
    ev: Evaluation,
    data: dict[str, Any],
    req: PackageRequirements,
    started: dt.datetime,
    finished: dt.datetime,
) -> None:
    meta = data["metadata"]
    raw_time = meta.get("timestamp")
    timestamp = _utc(raw_time)
    if timestamp is None:
        ev.add("invalid", "report metadata.timestamp is missing or invalid")
    else:
        # Kani emits RFC 3339, sometimes at whole-second precision.
        earliest = started if "." in raw_time else started.replace(microsecond=0)
        if not earliest <= timestamp <= finished:
            ev.add("stale", f"report timestamp {raw_time} is outside this run ({started} to {finished})")
    if meta.get("kani_version") != KANI_VERSION:
        ev.add("invalid", f"Kani version mismatch: {meta.get('kani_version')!r}")
    if meta.get("target") != TARGET:
        ev.add("invalid", f"target mismatch: {meta.get('target')!r}")
    if meta.get("build_mode") not in ("debug", "release"):
        ev.add("invalid", f"unknown build_mode: {meta.get('build_mode')!r}")
    project = data.get("project")
    crates = project.get("crate_name") if isinstance(project, dict) else None
    if crates != [req.crate_name]:
        ev.add("invalid", f"report crate {crates!r} does not match {req.crate_name!r}")

    tools = data.get("tools")
    if not isinstance(tools, dict):
        ev.add("invalid", "report tools object is missing")
        return
    if tools.get("kani") != KANI_VERSION:
        ev.add("invalid", f"tools.kani mismatch: {tools.get('kani')!r}")
    if tools.get("cbmc") not in (CBMC_VERSION, f"{CBMC_VERSION} (cbmc-{CBMC_VERSION})"):
        ev.add("invalid", f"tools.cbmc mismatch: {tools.get('cbmc')!r}")
    if tools.get("rustc") != RUSTC_VERSION:
        ev.add("invalid", f"tools.rustc mismatch: {tools.get('rustc')!r}")
    # Built-in CaDiCaL has no separate version; CBMC provides its identity.
    solvers = tools.get("solvers")
    if not (
        isinstance(solvers, list)
        and len(solvers) == 1
        and isinstance(solvers[0], dict)
        and solvers[0].get("name") == req.solver
    ):
        ev.add("invalid", f"tools.solvers {solvers!r} does not identify only {req.solver!r}")


def _index(
    ev: Evaluation, entries: Any, section: str, key: str = "harness_id"
) -> dict[str, dict[str, Any]]:
    # Kani writes these arrays in different orders. Every join is by the full ID.
    rows: dict[str, dict[str, Any]] = {}
    if not isinstance(entries, list):
        ev.add("invalid", f"{section} list is missing or malformed")
        return rows
    for entry in entries:
        name = entry.get(key) if isinstance(entry, dict) else None
        if not isinstance(name, str) or not name.strip():
            ev.add("invalid", f"malformed {section} entry")
        elif name in rows:
            ev.add("invalid", f"duplicate {section} entry: {name}")
        else:
            rows[name] = entry
    return rows


def _check_counts(
    ev: Evaluation, label: str, recorded: dict[str, Any], expected: dict[str, int]
) -> None:
    mismatches = [
        f"{key}={recorded.get(key)!r} (expected {value})"
        for key, value in expected.items()
        if type(recorded.get(key)) is not int or recorded[key] != value
    ]
    if mismatches:
        ev.add("invalid", f"{label} mismatch: {', '.join(mismatches)}")


def _source_unwind(
    root: Path,
    req: PackageRequirements,
    meta: dict[str, Any],
    sources: dict[str, list[str]],
) -> tuple[int | None, str | None]:
    source = meta.get("source")
    if not isinstance(source, dict):
        return None, "harness source metadata is missing"
    file_name, line = source.get("file"), source.get("start_line")
    if not isinstance(file_name, str) or not file_name.startswith(req.source_prefix) or ".." in Path(file_name).parts:
        return None, f"harness source is outside {req.source_prefix}: {file_name!r}"
    if type(line) is not int or line <= 0:
        return None, "harness start_line is missing"
    if file_name not in sources:
        path = root / file_name
        try:
            if path.suffix != ".rs" or not path.resolve().is_relative_to((root / req.source_prefix).resolve()):
                return None, f"not a Rust source under {req.source_prefix}: {file_name!r}"
            sources[file_name] = mask_rust_literals_and_comments(path.read_text(encoding="utf-8")).splitlines()
        except (OSError, ValueError) as error:
            return None, f"cannot read harness source {file_name}: {error}"
    lines = sources[file_name]
    function = meta["pretty_name"].rsplit("::", 1)[-1]
    if line > len(lines) or not re.search(rf"\bfn\s+{re.escape(function)}\s*\(", lines[line - 1]):
        return None, f"source {file_name}:{line} does not define {function}"
    # Read the adjacent attribute block, including attributes split over lines.
    index, depth = line - 1, 0
    while index:
        previous = lines[index - 1].strip()
        if not depth and previous and not previous.endswith("]"):
            break
        depth += previous.count("]") - previous.count("[")
        index -= 1
    attrs = "\n".join(lines[index:line - 1])
    if not re.search(r"#\s*\[\s*kani\s*::\s*proof\s*\]", attrs):
        return None, f"source {file_name}:{line} lacks #[kani::proof]"
    bounds = re.findall(r"#\s*\[\s*kani\s*::\s*unwind\s*\(\s*([0-9]+)\s*\)\s*\]", attrs)
    if len(bounds) > 1 or len(bounds) != len(re.findall(r"\bkani\s*::\s*unwind\b", attrs)):
        return None, "multiple or unsupported unwind attributes"
    return (int(bounds[0]) if bounds else None), None


def _check_metadata(ev: Evaluation, req: PackageRequirements, meta: dict[str, Any]) -> None:
    name = meta["pretty_name"]
    attrs = meta.get("attributes")
    if not isinstance(attrs, dict) or attrs.get("kind") != "Proof" or attrs.get("should_panic") is not False:
        ev.add("invalid", f"{name}: harness is not a non-panicking Proof harness")
    if meta.get("crate_name") != req.crate_name:
        ev.add("invalid", f"{name}: crate_name is {meta.get('crate_name')!r}")
    if meta.get("is_automatically_generated") is not False:
        ev.add("incomplete", f"{name}: missing evidence of a manual proof harness")
    if meta.get("is_bounded") is not False:
        ev.add("incomplete", f"{name}: boundedness is not reported as false")


def _check_configuration(
    ev: Evaluation, req: PackageRequirements, name: str, row: dict[str, Any] | None
) -> dict[str, Any]:
    if row is None:
        ev.add("incomplete", f"{name}: cbmc solver/configuration evidence is missing")
        return {}
    meta = row.get("cbmc_metadata")
    version = meta.get("version") if isinstance(meta, dict) else None
    if version != CBMC_VERSION:
        ev.add("invalid", f"{name}: cbmc_metadata version mismatch: {version!r}")
    config = row.get("configuration")
    if not isinstance(config, dict):
        ev.add("invalid", f"{name}: cbmc configuration is malformed")
        return {"cbmc_version": version}
    solver, bits = config.get("solver"), config.get("object_bits")
    if solver != req.solver:
        ev.add("invalid", f"{name}: solver {solver!r} != {req.solver!r}")
    if type(bits) is not int or bits <= 0:
        ev.add("invalid", f"{name}: invalid cbmc object_bits {bits!r}")
    return {"cbmc_version": version, "solver": solver, "object_bits": bits}


def _check_outcome(ev: Evaluation, name: str, status: str, detail: dict[str, Any]) -> bool:
    """Only a confirmed property failure can provide a counterexample."""
    if status in {"unknown", "undetermined"}:
        ev.add("unproved", f"{name}: harness outcome {status}")
    elif status not in {"success", "failure"}:
        ev.add("incomplete", f"{name}: harness outcome {status!r}")
    if type(detail.get("has_errors")) is not bool:
        ev.add("invalid", f"{name}: missing or malformed error_details")
        return False
    if not detail["has_errors"]:
        if status == "failure" or any(key in detail for key in ("error_type", "exit_status", "failed_properties_type")):
            ev.add("invalid", f"{name}: has_errors=false contradicts failure evidence")
        return False
    if status == "success":
        ev.add("invalid", f"{name}: successful outcome contradicts has_errors=true")
    exit_status, error_type = detail.get("exit_status"), detail.get("error_type")
    if not isinstance(error_type, str) or not isinstance(exit_status, str):
        ev.add("invalid", f"{name}: error_details lacks error_type/exit_status")
    elif exit_status == "timeout":
        ev.add("incomplete", f"{name}: CBMC timed out ({error_type})")
    elif exit_status == "out_of_memory":
        ev.add("incomplete", f"{name}: CBMC ran out of memory ({error_type})")
    elif exit_status.startswith("exit_code_"):
        ev.add("incomplete", f"{name}: CBMC exited with status {exit_status.removeprefix('exit_code_')} ({error_type})")
    elif exit_status != "properties_failed":
        ev.add("invalid", f"{name}: unknown Kani exit_status {exit_status!r}")
    elif error_type == "property_error":
        ev.add("incomplete", f"{name}: Kani property_error")
    elif error_type in {"assertion_failure", "verification_failure"}:
        expected = "PanicsOnly" if error_type == "assertion_failure" else "Other"
        if detail.get("failed_properties_type") != expected:
            ev.add("invalid", f"{name}: failed_properties_type contradicts {error_type}")
        else:
            return status == "failure"
    else:
        ev.add("unproved", f"{name}: unresolved Kani failure {error_type!r}")
    return False


def _check_properties(ev: Evaluation, name: str, checks: list[Any], recorded: Any) -> None:
    expected, error = _expected_property_counts(checks)
    if expected is None:
        ev.add("invalid", f"{name}: {error}")
    elif not isinstance(recorded, dict):
        ev.add("invalid", f"{name}: property_details entry is missing or malformed")
    elif all(recorded.get(key) is None for key in expected):
        ev.add("incomplete", f"{name}: property_details are unmeasured: {recorded.get('error', '')}")
    else:
        if recorded.get("error") is not None:
            ev.add("invalid", f"{name}: property_details contains an error alongside counts")
        _check_counts(ev, f"{name}: property_details", recorded, expected)


def _check_result(
    ev: Evaluation,
    observation: dict[str, Any],
    result: dict[str, Any],
    detail: dict[str, Any],
    required: HarnessRequirement | None,
) -> None:
    name, status = result["harness_id"], _norm(result.get("status"))
    confirmed_failure = _check_outcome(ev, name, status, detail)
    checks = result.get("checks")
    if not isinstance(checks, list):
        ev.add("invalid", f"{name}: checks array is missing")
        return
    _check_properties(ev, name, checks, observation["property_details"])
    covers: dict[str, str] = observation["covers"]
    ids: set[int] = set()
    assertions: list[int] = []
    source = observation.get("source")
    non_cover = passed = failed = 0
    for check in checks:
        if not isinstance(check, dict):
            continue  # Already rejected while checking property counts.
        check_id = check.get("id")
        category = _norm(check.get("category"))
        outcome = _norm(check.get("status"))
        description = check.get("description")
        if type(check_id) is not int or check_id <= 0 or check_id in ids:
            ev.add("invalid", f"{name}: missing or duplicate check ID {check_id!r}")
            continue
        ids.add(check_id)
        if not category or not isinstance(description, str):
            ev.add("invalid", f"{name}: check {check_id} lacks category or description")
            continue
        if category == "cover":
            if description in covers:
                ev.add("invalid", f"{name}: duplicate cover {description!r}")
            covers[description] = check.get("status")
            if outcome not in {"satisfied", "unsatisfiable", "unreachable", "undetermined", "unknown"}:
                ev.add("invalid", f"{name}: invalid cover status {outcome!r} for {description!r}")
            continue
        non_cover += 1
        if outcome == "success":
            passed += 1
            # Kani 0.68 also labels implicit arithmetic checks as assertions.
            # Plain assert! retains its source (possibly a shared proof helper);
            # assert_eq!/assert_ne! may only retain Rust's comparison panic site.
            location = check.get("location")
            if category == "assertion" and (
                (description.startswith("assertion failed:") and isinstance(location, dict)
                 and isinstance(source, dict) and location.get("file") == source.get("file"))
                or (check.get("function") == "core::panicking::assert_failed_inner"
                    and observation.get("comparison_in_harness"))
            ):
                assertions.append(check_id)
        elif outcome == "unreachable":
            continue
        elif outcome in {"failure", "undetermined", "unknown", "error"}:
            failed += outcome == "failure"
            category, message = _failure_category(check)
            if category == "counterexample" and not confirmed_failure:
                ev.add("invalid", f"{name}: failed check contradicts outcome or error_details: {message}")
            else:
                ev.add(category, f"{name}: {message}")
        else:
            ev.add("invalid", f"{name}: invalid proof status {outcome!r} for {description!r}")
    if confirmed_failure and not failed:
        ev.add("unproved", f"{name}: failed without a failed check record")
    observation["assertion_ids"] = assertions
    if status == "success" and (not passed or (required and not assertions)):
        ev.add("incomplete", f"{name}: no reachable harness assertion passed")
    if required:
        for cover in required.covers:
            if cover not in covers:
                ev.add("missing", f"{name}: required cover missing: {cover}")
            elif _norm(covers[cover]) != "satisfied":
                ev.add("incomplete", f"{name}: required cover {cover!r} status is {covers[cover]!r}")
    ev.summary["checks"] += non_cover
    ev.summary["passed"] += passed
    ev.summary["covers"] += len(covers)
    ev.summary["covers_satisfied"] += sum(_norm(value) == "satisfied" for value in covers.values())


def evaluate_report(
    data: Any,
    req: PackageRequirements,
    started: dt.datetime,
    root: Path = WORKSPACE_ROOT,
    *,
    finished: dt.datetime | None = None,
) -> Evaluation:
    ev = Evaluation()
    if not isinstance(data, dict) or not isinstance(data.get("metadata"), dict):
        ev.add("invalid", "unknown Kani report format (metadata missing)")
        return ev
    meta = data["metadata"]
    if "schema_version" in data or meta.get("version") != "1.0":
        ev.add("invalid", f"unsupported Kani report schema/version: {data.get('schema_version', meta.get('version'))!r}")
        return ev
    _check_environment(ev, data, req, started, finished or dt.datetime.now(dt.timezone.utc))
    ev.summary = {
        "schema": "kani-1.0",
        "timestamp": meta.get("timestamp"),
        "target": meta.get("target"),
        "tools": data.get("tools"),
        "build_mode": meta.get("build_mode"),
        "coverage_enabled": data["coverage"].get("enabled") if isinstance(data.get("coverage"), dict) else None,
        "required": len(req.harnesses),
        "harness_specs": [],
        "checks": 0,
        "passed": 0,
        "covers": 0,
        "covers_satisfied": 0,
    }
    ver = data.get("verification_results")
    if not isinstance(ver, dict) or not isinstance(ver.get("summary"), dict):
        ev.add("invalid", "verification_results summary is malformed")
        return ev
    metas = _index(ev, data.get("harness_metadata"), "harness_metadata", "pretty_name")
    results = _index(ev, ver.get("results"), "verification results")
    properties = _index(ev, data.get("property_details"), "property_details")
    errors = _index(ev, data.get("error_details"), "error_details")
    cbmc = _index(ev, data.get("cbmc"), "cbmc")
    summary = ver["summary"]
    if summary.get("status") != "completed":
        ev.add("incomplete", f"Kani run status is {summary.get('status')!r}")
    successful = sum(_norm(row.get("status")) == "success" for row in results.values())
    _check_counts(
        ev, "summary execution counts", summary,
        {"total_harnesses": len(metas), "executed": len(results)},
    )
    _check_counts(
        ev, "summary success/failure counts", summary,
        {"successful": successful, "failed": len(results) - successful},
    )
    if not results:
        ev.add("missing", "Kani report selected no harnesses")
    for section, rows in (
        ("result", results), ("cbmc", cbmc), ("error_details", errors), ("property_details", properties)
    ):
        for name in sorted(rows.keys() - metas.keys()):
            ev.add("invalid", f"{name}: {section} has no harness metadata")

    required = {h.name: h for h in req.harnesses}
    sources: dict[str, list[str]] = {}
    solvers: set[str] = set()
    object_bits: set[int] = set()
    for name in (*required, *sorted(metas.keys() - required.keys())):
        harness = required.get(name)
        item, result = metas.get(name), results.get(name)
        observation: dict[str, Any] = {
            "name": name,
            "status": result.get("status") if result is not None else None,
            "property_details": properties.get(name, {}).get("property_details"),
            "covers": {},
        }
        ev.summary["harness_specs"].append(observation)
        if item is None:
            ev.add("missing", f"required harness missing (not selected or compiled): {name}")
            continue
        _check_metadata(ev, req, item)
        observation["source"] = item.get("source")
        if harness:
            unwind, error = _source_unwind(root, req, item, sources)
            if error:
                ev.add("invalid", f"{name}: {error}")
            else:
                observation["unwind"] = unwind
                source = item["source"]
                lines = sources[source["file"]]
                start, end = source["start_line"], source.get("end_line")
                if type(end) is int and start <= end <= len(lines):
                    body = "\n".join(lines[start - 1:end])
                    observation["comparison_in_harness"] = bool(re.search(r"\bassert_(?:eq|ne)\s*!", body))
                bound = harness.unwind
                if unwind != bound:
                    insufficient = bound is not None and (unwind is None or unwind < bound)
                    ev.add(
                        "incomplete" if insufficient else "invalid",
                        f"{name}: source unwind {unwind!r} does not establish reviewed bound {bound!r}",
                    )
        config = _check_configuration(ev, req, name, cbmc.get(name))
        observation.update(config)
        if isinstance(config.get("solver"), str):
            solvers.add(config["solver"])
        if type(config.get("object_bits")) is int:
            object_bits.add(config["object_bits"])
        if result is None:
            ev.add("incomplete", f"selected harness was not executed: {name}")
        else:
            _check_result(ev, observation, result, errors.get(name, {}), harness)
    ev.summary.update(harnesses=len(results), solvers=sorted(solvers), object_bits=sorted(object_bits))
    return ev


def _missing_tool(stderr: str, code: int | None) -> bool:
    low = stderr.lower()
    return any(word in low for word in ("no such command: `kani`", "no such command: kani", "kani: command not found")) or (
        "cargo-kani" in low and "not found" in low
    ) or (code == 127 and "kani" in low)


def _trust_items(root: Path) -> list[str]:
    found: list[str] = []
    for path in rust_sources(root):
        try:
            text = mask_rust_literals_and_comments(path.read_text(encoding="utf-8"))
        except (OSError, UnicodeError) as error:
            raise CheckError("trust", f"cannot inspect Kani trust boundary in {path}: {error}") from error
        for match in re.finditer(r"(?:\bkani\s*::\s*|#\s*\[\s*)(stub(?:_verified)?)\b", text):
            number = text.count("\n", 0, match.start()) + 1
            found.append(f"{path.relative_to(root)}:{number}: kani::{match[1]}")
    return found


def verify(run: Run) -> list[tuple[str, str]]:
    trust = _trust_items(run.root / run.req.source_root)
    if trust:
        return [("trust", f"unauthorized Kani stub: {item}") for item in trust]
    report = run.directory / "kani.json"
    if report.exists() or report.is_symlink():
        raise CheckError("stale", f"refusing pre-existing Kani report: {report}")
    # Keep available failing inputs in stdout.log without generating source files.
    command = [
        "cargo", "kani", "-p", run.req.package, "-Z", "unstable-options",
        "-Z", "concrete-playback", "--concrete-playback=print", "--export-json", str(report),
    ]
    started = dt.datetime.now(dt.timezone.utc)
    proc = run.execute(command)
    finished = dt.datetime.now(dt.timezone.utc)
    if _missing_tool(proc.stderr, proc.returncode):
        raise CheckError("tool-missing", f"tool missing: cargo kani / kani {KANI_VERSION}")
    if not report.is_file() or report.is_symlink():
        raise CheckError("incomplete", f"Kani exited with status {proc.returncode} without a regular JSON report: "
                         + "\n".join(proc.stderr.splitlines()[-8:]))
    try:
        data = json.loads(report.read_text(encoding="utf-8"), object_pairs_hook=unique_fields)
    except (OSError, ValueError) as error:
        raise CheckError("incomplete", f"Kani JSON report is incomplete or unreadable: {error}") from error
    ev = evaluate_report(data, run.req, started, run.root, finished=finished)
    if proc.returncode != 0 and not any(
        category in {"counterexample", "incomplete", "unproved"} for category, _ in ev.findings
    ):
        ev.add(
            "unproved" if proc.returncode == 1 else "incomplete",
            f"Kani exited with status {proc.returncode}",
        )
    run.details.update(ev.summary)
    return ev.findings


def main(argv: list[str] | None = None) -> int:
    return run_check("kani", verify, argv)


if __name__ == "__main__":
    raise SystemExit(main())
