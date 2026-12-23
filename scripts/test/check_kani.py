#!/usr/bin/env python3
"""Run Kani once for a package and validate its pinned 0.68 JSON evidence."""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
KANI_VERSION = "0.68.0"
CBMC_VERSION = "6.11.0"
RUSTC_VERSION = "rustc 1.100.0-nightly (8925ea358 2026-08-20)"
TARGET = "x86_64-unknown-linux-gnu"
FRESHNESS = dt.timedelta(seconds=60)
TIMEOUT = 3600


@dataclass(frozen=True)
class HarnessRequirement:
    name: str
    unwind: int | None = None
    covers: tuple[str, ...] = ()


@dataclass(frozen=True)
class PackageRequirements:
    crate_name: str
    source_root: str
    source_prefix: str
    harnesses: tuple[HarnessRequirement, ...]
    solver: str = "cadical"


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


KANI_PACKAGES = {
    "rsext4": PackageRequirements(
        "rsext4",
        "fs/rsext4",
        "fs/rsext4/src/",
        (
            HarnessRequirement("directory_entry_parse_is_total", 2, ("entry_parse_succeeds",)),
            HarnessRequirement(
                "directory_block_walk_ends_inside_its_block",
                5,
                ("walk_yields_multiple_entries", "two_twelve_byte_records"),
            ),
            HarnessRequirement("directory_block_yields_two_twelve_byte_records", 3),
            HarnessRequirement("group_descriptor_decode_is_total_and_stays_in_its_record", 2),
            HarnessRequirement("extent_records_decode_reads_only_twelve_bytes"),
            HarnessRequirement("extent_node_parse_is_total", 3),
            HarnessRequirement("superblock_decode_reads_only_its_record"),
            HarnessRequirement("software_crc32c_tail_step_equals_bitwise_definition"),
            HarnessRequirement("software_crc32c_tables_equal_bitwise_definition", 9),
        ),
    ),
    "ax-memory-addr": PackageRequirements(
        "ax_memory_addr",
        "memory/memory_addr",
        "memory/memory_addr/src/",
        (
            HarnessRequirement(
                "alignment_helpers_match_u128_quotient_and_remainder",
                covers=("aligned_remainder_zero", "unaligned_remainder_nonzero"),
            ),
            HarnessRequirement(
                "align_up_matches_ceiling_when_representable",
                covers=("round_up_when_unaligned", "highest_aligned_address_unchanged"),
            ),
            HarnessRequirement("align_up_highest_aligned_address_is_unchanged"),
            HarnessRequirement(
                "addr_range_try_new_matches_endpoint_order",
                covers=("start_before_end", "empty_range", "start_after_end"),
            ),
            HarnessRequirement(
                "addr_range_try_from_start_size_checks_overflow",
                covers=("max_start_zero_size", "max_start_one_size_overflow", "small_start_size_overflow"),
            ),
            HarnessRequirement(
                "addr_range_membership_and_overlap_match_set_semantics",
                covers=("empty_range_inside_nonempty_range", "endpoints_touch", "overlapping_ranges"),
            ),
            HarnessRequirement(
                "page_iter_4k_construction_and_one_step",
                covers=("nonempty_aligned_range", "empty_aligned_range", "unaligned_bounds"),
            ),
            HarnessRequirement(
                "page_iter_2m_construction_and_one_step",
                covers=("nonempty_aligned_range", "empty_aligned_range", "unaligned_bounds"),
            ),
            HarnessRequirement(
                "page_iter_1g_construction_and_one_step",
                covers=("nonempty_aligned_range", "empty_aligned_range", "unaligned_bounds"),
            ),
            HarnessRequirement("page_iter_rejects_invalid_page_sizes"),
            HarnessRequirement(
                "dyn_page_iter_construction_and_one_step",
                covers=("valid_nonempty_aligned_range", "invalid_page_size", "one_byte_page_nonempty"),
            ),
        ),
    ),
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


@dataclass(frozen=True)
class CheckResult:
    ok: bool
    category: str
    messages: tuple[str, ...]
    summary: dict[str, Any]


def _utc(value: Any) -> dt.datetime | None:
    match = re.fullmatch(
        r"(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?Z",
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


def _leaf(name: str) -> str:
    return name.rsplit("::", 1)[-1]


def _norm(value: Any) -> str:
    return value.strip().lower() if isinstance(value, str) else ""


def _failure_category(check: dict[str, Any]) -> tuple[str, str]:
    text = " ".join(str(check.get(k, "")) for k in ("id", "description", "category", "function"))
    low = text.lower()
    category = _norm(check.get("category"))
    status = _norm(check.get("status"))
    if category == "unwinding" or "unwind" in low:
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


def _error_detail_category(detail: dict[str, Any]) -> tuple[str | None, str]:
    if detail.get("has_errors") is not True:
        return None, ""
    exit_status = detail.get("exit_status")
    error_type = detail.get("error_type")
    if not isinstance(error_type, str) or not isinstance(exit_status, str):
        return "invalid", "error_details with has_errors=true lacks error_type/exit_status"
    if exit_status == "timeout":
        return "incomplete", f"CBMC timed out ({error_type})"
    if exit_status == "out_of_memory":
        return "incomplete", f"CBMC ran out of memory ({error_type})"
    if exit_status.startswith("exit_code_"):
        return "incomplete", f"CBMC exited with status {exit_status.removeprefix('exit_code_')} ({error_type})"
    if exit_status == "properties_failed":
        if error_type == "property_error":
            return "incomplete", f"Kani property_error (exit_status={exit_status})"
        return None, ""
    return "invalid", f"unknown Kani error_details exit_status {exit_status!r} (error_type={error_type!r})"


def _source_unwind(root: Path, req: PackageRequirements, meta: dict[str, Any]) -> tuple[int | None, str | None]:
    source = meta.get("source")
    if not isinstance(source, dict):
        return None, "harness source metadata is missing"
    file_name, line = source.get("file"), source.get("start_line")
    if not isinstance(file_name, str) or not file_name.startswith(req.source_prefix) or ".." in Path(file_name).parts:
        return None, f"harness source is outside {req.source_prefix}: {file_name!r}"
    if not isinstance(line, int) or line <= 0:
        return None, "harness start_line is missing"
    try:
        lines = (root / file_name).read_text(encoding="utf-8").splitlines()
    except OSError as error:
        return None, f"cannot read harness source {file_name}: {error}"
    collected, index = [], min(len(lines), line - 1)
    while index > 0:
        stripped = lines[index - 1].strip()
        if stripped == "" or stripped.startswith(("#[", "//", "*")):
            collected.append(lines[index - 1])
            index -= 1
        else:
            break
    found = [
        int(m.group(1))
        for m in re.finditer(r"#\s*\[\s*kani::unwind\s*\(\s*(\d+)\s*\)\s*\]", "\n".join(collected))
    ]
    if len(found) > 1:
        return None, "multiple unwind attributes"
    return (found[0] if found else None), None


def evaluate_report(
    data: Any,
    req: PackageRequirements,
    started: dt.datetime,
    root: Path = WORKSPACE_ROOT,
) -> Evaluation:
    ev = Evaluation()
    if not isinstance(data, dict):
        ev.add("invalid", "Kani report root is not an object")
        return ev
    meta = data.get("metadata")
    if not isinstance(meta, dict):
        ev.add("invalid", "unknown Kani report format (metadata missing)")
        return ev
    if data.get("schema_version") is not None or meta.get("version") != "1.0":
        ev.add("invalid", f"unsupported Kani report schema/version: {data.get('schema_version') or meta.get('version')!r}")
        return ev
    timestamp = _utc(meta.get("timestamp"))
    if timestamp is None:
        ev.add("invalid", "report metadata.timestamp is missing or invalid")
    elif timestamp < started - FRESHNESS:
        ev.add("stale", f"report timestamp {meta.get('timestamp')} predates this run")
    if meta.get("kani_version") != KANI_VERSION:
        ev.add("invalid", f"Kani version mismatch: {meta.get('kani_version')!r}")
    if meta.get("target") != TARGET:
        ev.add("invalid", f"target mismatch: {meta.get('target')!r}")
    if not isinstance(meta.get("build_mode"), str) or not meta["build_mode"]:
        ev.add("invalid", "report build_mode is missing")
    tools = data.get("tools")
    if not isinstance(tools, dict):
        ev.add("invalid", "report tools object is missing")
    else:
        if tools.get("kani") != KANI_VERSION:
            ev.add("invalid", f"tools.kani mismatch: {tools.get('kani')!r}")
        if not str(tools.get("cbmc", "")).startswith(CBMC_VERSION):
            ev.add("invalid", f"tools.cbmc mismatch: {tools.get('cbmc')!r}")
        if tools.get("rustc") != RUSTC_VERSION:
            ev.add("invalid", f"tools.rustc mismatch: {tools.get('rustc')!r}")
    project = data.get("project")
    crates = project.get("crate_name") if isinstance(project, dict) else None
    crates = [crates] if isinstance(crates, str) else crates
    if not isinstance(crates, list) or req.crate_name not in crates:
        ev.add("invalid", f"report crate {crates!r} does not include {req.crate_name!r}")

    ver = data.get("verification_results")
    if not isinstance(ver, dict) or not isinstance(ver.get("summary"), dict) or not isinstance(ver.get("results"), list):
        ev.add("invalid", "verification_results summary/results are malformed")
        return ev
    summary, results = ver["summary"], ver["results"]
    if summary.get("status") != "completed":
        ev.add("incomplete", f"Kani run status is {summary.get('status')!r}")
    successful = sum(
        1 for item in results
        if isinstance(item, dict) and _norm(item.get("status")) == "success"
    )
    total_harnesses = summary.get("total_harnesses")
    if (
        not isinstance(total_harnesses, int)
        or isinstance(total_harnesses, bool)
        or total_harnesses < len(results)
        or summary.get("executed") != len(results)
    ):
        ev.add("invalid", "summary execution counts do not match recorded results")
    if summary.get("successful") != successful or summary.get("failed") != len(results) - successful:
        ev.add("invalid", "summary success/failure counts do not match recorded results")
    if not results:
        ev.add("missing", "Kani report selected no harnesses")

    meta_items = data.get("harness_metadata")
    metas: dict[str, dict[str, Any]] = {}
    if not isinstance(meta_items, list):
        ev.add("invalid", "harness_metadata is missing")
        meta_items = []
    for item in meta_items:
        if not isinstance(item, dict) or not isinstance(item.get("pretty_name"), str):
            ev.add("invalid", "malformed harness_metadata entry")
        elif item["pretty_name"] in metas:
            ev.add("invalid", f"duplicate harness metadata: {item['pretty_name']}")
        else:
            metas[item["pretty_name"]] = item
    if isinstance(total_harnesses, int) and not isinstance(total_harnesses, bool) and total_harnesses != len(meta_items):
        ev.add("invalid", "summary total_harnesses does not match harness_metadata")

    results_map: dict[str, dict[str, Any]] = {}
    for item in results:
        if not isinstance(item, dict) or not isinstance(item.get("harness_id"), str):
            ev.add("invalid", "malformed verification result")
        elif item["harness_id"] in results_map:
            ev.add("invalid", f"duplicate result: {item['harness_id']}")
        else:
            results_map[item["harness_id"]] = item

    property_map: dict[str, Any] = {}
    raw_properties = data.get("property_details")
    if not isinstance(raw_properties, list):
        ev.add("invalid", "property_details list is missing")
        raw_properties = []
    for entry in raw_properties:
        if not isinstance(entry, dict) or not isinstance(entry.get("harness_id"), str):
            ev.add("invalid", "malformed property_details entry")
        elif entry["harness_id"] in property_map:
            ev.add("invalid", f"duplicate property_details entry: {entry['harness_id']}")
        else:
            property_map[entry["harness_id"]] = entry.get("property_details")

    error_details: dict[str, dict[str, Any]] = {}
    raw_errors = data.get("error_details")
    if not isinstance(raw_errors, list):
        ev.add("invalid", "error_details list is missing")
        raw_errors = []
    for entry in raw_errors:
        if not isinstance(entry, dict) or not isinstance(entry.get("harness_id"), str):
            ev.add("invalid", "malformed error_details entry")
        elif entry["harness_id"] in error_details:
            ev.add("invalid", f"duplicate error_details entry: {entry['harness_id']}")
        else:
            error_details[entry["harness_id"]] = entry
    cbmc: dict[str, dict[str, Any]] = {}
    raw_cbmc = data.get("cbmc")
    if not isinstance(raw_cbmc, list):
        ev.add("invalid", "cbmc configuration list is missing")
        raw_cbmc = []
    for entry in raw_cbmc:
        if isinstance(entry, dict) and isinstance(entry.get("harness_id"), str):
            cbmc[entry["harness_id"]] = entry

    passed = checks_total = covers_total = covers_ok = 0
    solvers: set[str] = set()
    object_bits: set[int] = set()
    for name, result in results_map.items():
        meta_item = metas.get(name)
        if meta_item is None:
            ev.add("invalid", f"{name}: result has no harness metadata")
            continue
        detail = error_details.get(name)
        if detail is None:
            ev.add("invalid", f"{name}: result has no error_details entry")
            detail = {}
        detail_category, detail_message = _error_detail_category(detail)
        if detail_category:
            ev.add(detail_category, f"{name}: {detail_message}")
        attrs = meta_item.get("attributes")
        if not isinstance(attrs, dict) or attrs.get("kind") != "Proof" or attrs.get("should_panic") is not False:
            ev.add("invalid", f"{name}: harness is not a non-panicking Proof harness")
        if meta_item.get("crate_name") != req.crate_name:
            ev.add("invalid", f"{name}: crate_name is {meta_item.get('crate_name')!r}")
        if meta_item.get("is_automatically_generated") is True:
            ev.add("incomplete", f"{name}: automatically generated harness")
        if meta_item.get("is_bounded") is not False:
            ev.add("incomplete", f"{name}: boundedness is not reported as false")
        checks = result.get("checks")
        if not isinstance(checks, list):
            ev.add("invalid", f"{name}: checks array is missing")
            continue
        expected_counts, count_error = _expected_property_counts(checks)
        recorded_counts = property_map.get(name)
        if recorded_counts is None:
            ev.add("invalid", f"{name}: property_details entry is missing")
        elif not isinstance(recorded_counts, dict):
            ev.add("invalid", f"{name}: property_details is malformed")
        elif count_error is not None:
            ev.add("invalid", f"{name}: {count_error}")
        else:
            count_fields = ("total_properties", *PROPERTY_COUNT_FIELDS)
            values = [recorded_counts.get(field) for field in PROPERTY_COUNT_FIELDS]
            if all(recorded_counts.get(field) is None for field in count_fields):
                error_message = recorded_counts.get("error")
                suffix = f": {error_message}" if isinstance(error_message, str) and error_message else ""
                ev.add("incomplete", f"{name}: property_details are unmeasured{suffix}")
            elif any(
                not isinstance(value, int) or isinstance(value, bool) or value < 0
                for value in values
            ):
                ev.add("invalid", f"{name}: property_details counts are missing or malformed")
            else:
                mismatches = [
                    f"{field}={recorded_counts.get(field)!r} (expected {expected_counts[field]})"
                    for field in count_fields
                    if recorded_counts.get(field) != expected_counts[field]
                ]
                if mismatches:
                    ev.add(
                        "invalid",
                        f"{name}: property_details mismatch: {', '.join(mismatches)}",
                    )
        covers = [c for c in checks if isinstance(c, dict) and _norm(c.get("category")) == "cover"]
        proofs = [c for c in checks if isinstance(c, dict) and _norm(c.get("category")) != "cover"]
        good_proofs = [c for c in proofs if _norm(c.get("status")) == "success"]
        unreachable = [c for c in proofs if _norm(c.get("status")) == "unreachable"]
        checks_total += len(proofs)
        passed += len(good_proofs)
        covers_total += len(covers)
        covers_ok += sum(1 for c in covers if _norm(c.get("status")) == "satisfied")
        status = _norm(result.get("status"))
        failed = [c for c in proofs if _norm(c.get("status")) == "failure"]
        detail_is_incomplete = detail_category == "incomplete"
        if status == "failure":
            if failed:
                for check in failed:
                    cat, msg = _failure_category(check)
                    ev.add(cat, f"{name}: {msg}")
            elif not detail_is_incomplete:
                error_type = detail.get("error_type", "missing")
                exit_status = detail.get("exit_status", "missing")
                cat = "unproved" if detail.get("has_errors") is True else "invalid"
                ev.add(cat, f"{name}: failed without a failed check record (error_type={error_type}, exit_status={exit_status})")
        elif status == "success":
            for check in proofs:
                cst = _norm(check.get("status"))
                if cst == "failure":
                    cat, msg = _failure_category(check)
                    ev.add(cat, f"{name}: {msg}")
                elif cst in {"undetermined", "unknown"}:
                    ev.add("unproved", f"{name}: unresolved check {check.get('description', cst)}")
                elif cst == "error":
                    ev.add("incomplete", f"{name}: check failed to run {check.get('description', cst)}")
            if not proofs:
                ev.add("incomplete", f"{name}: no assertion checks generated")
            elif not good_proofs:
                msg = "vacuous proof, every assertion is unreachable" if unreachable and len(unreachable) == len(proofs) else "no assertion check passed"
                ev.add("incomplete", f"{name}: {msg}")
        elif status in {"undetermined", "unknown"}:
            ev.add("unproved", f"{name}: harness outcome {result.get('status')!r}")
        elif status == "error":
            if not detail_is_incomplete:
                error_type = detail.get("error_type", "missing")
                exit_status = detail.get("exit_status", "missing")
                ev.add("incomplete", f"{name}: harness outcome error (error_type={error_type}, exit_status={exit_status})")
        else:
            ev.add("incomplete", f"{name}: harness outcome {result.get('status')!r}")

    harness_specs: list[dict[str, Any]] = []
    for required in req.harnesses:
        matching_meta = [n for n in metas if n == required.name or _leaf(n) == required.name]
        matching_results = [n for n in results_map if n == required.name or _leaf(n) == required.name]
        matching_cbmc = [n for n in cbmc if n == required.name or _leaf(n) == required.name]
        if not matching_meta:
            ev.add("missing", f"required harness missing (not selected or compiled): {required.name}")
            continue
        if len(matching_meta) > 1:
            ev.add("invalid", f"required harness {required.name} has multiple metadata entries")
        meta_item = metas[matching_meta[0]]
        unwind, unwind_err = _source_unwind(root, req, meta_item)
        if unwind_err:
            ev.add("invalid", f"{required.name}: {unwind_err}")
        elif unwind != required.unwind:
            cat = "incomplete" if required.unwind is not None and (unwind is None or unwind < required.unwind) else "invalid"
            ev.add(cat, f"{required.name}: source unwind {unwind!r} does not establish reviewed bound {required.unwind!r}")
        if not matching_cbmc:
            ev.add("incomplete", f"{required.name}: cbmc solver/configuration evidence is missing")
        else:
            config = cbmc[matching_cbmc[0]].get("configuration")
            cmeta = cbmc[matching_cbmc[0]].get("cbmc_metadata")
            if not isinstance(config, dict):
                ev.add("invalid", f"{required.name}: cbmc configuration is malformed")
            else:
                if config.get("solver") != req.solver:
                    ev.add("invalid", f"{required.name}: solver {config.get('solver')!r} != {req.solver!r}")
                if not isinstance(config.get("object_bits"), int) or config["object_bits"] <= 0:
                    ev.add("invalid", f"{required.name}: cbmc object_bits is missing")
                else:
                    solvers.add(str(config.get("solver")))
                    object_bits.add(config["object_bits"])
            if not isinstance(cmeta, dict) or not str(cmeta.get("version", "")).startswith(CBMC_VERSION):
                ev.add("invalid", f"{required.name}: cbmc_metadata version mismatch")
        if not matching_results:
            ev.add("incomplete", f"selected harness was not executed: {required.name}")
            continue
        checks = results_map[matching_results[0]].get("checks")
        covers = [c for c in checks if isinstance(c, dict) and _norm(c.get("category")) == "cover"] if isinstance(checks, list) else []
        for required_cover in required.covers:
            found = [c for c in covers if c.get("description") == required_cover]
            if not found:
                ev.add("missing", f"{required.name}: required cover missing: {required_cover}")
            elif len(found) > 1:
                ev.add("invalid", f"{required.name}: duplicate cover {required_cover!r}")
            elif _norm(found[0].get("status")) != "satisfied":
                ev.add(
                    "incomplete",
                    f"{required.name}: required cover {required_cover!r} status is {found[0].get('status')!r}",
                )
        harness_specs.append(
            {"name": required.name, "unwind": unwind, "covers": list(required.covers)}
        )

    ev.summary = {
        "schema": "kani-1.0",
        "target": meta.get("target"),
        "tools": {"kani": KANI_VERSION, "cbmc": CBMC_VERSION, "rustc": RUSTC_VERSION},
        "build_mode": meta.get("build_mode"),
        "command_features": "default",
        "solvers": sorted(solvers),
        "object_bits": sorted(object_bits),
        "coverage_enabled": data.get("coverage", {}).get("enabled") if isinstance(data.get("coverage"), dict) else None,
        "harnesses": len(results),
        "required": len(req.harnesses),
        "harness_specs": harness_specs,
        "checks": checks_total,
        "passed": passed,
        "covers": covers_total,
        "covers_satisfied": covers_ok,
    }
    return ev


def _category(findings: list[tuple[str, str]]) -> str:
    cats = {category for category, _ in findings}
    for name in ("counterexample", "incomplete", "unproved", "trust", "stale", "invalid", "missing"):
        if name in cats:
            return name
    return "invalid"


def _missing_tool(stderr: str, code: int | None) -> bool:
    low = stderr.lower()
    return any(word in low for word in ("no such command: `kani`", "no such command: kani", "kani: command not found")) or (
        "cargo-kani" in low and "not found" in low
    ) or (code == 127 and "kani" in low)


def _trust_items(root: Path) -> list[str]:
    source = root / "src"
    found: list[str] = []
    for path in sorted(source.rglob("*.rs")) if source.is_dir() else []:
        try:
            lines = path.read_text(encoding="utf-8").splitlines()
        except OSError:
            continue
        for number, line in enumerate(lines, 1):
            if re.search(r"#\s*\[\s*kani::stub\b|\bkani::stub\s*\(", line.split("//", 1)[0]):
                found.append(f"{path.relative_to(WORKSPACE_ROOT)}:{number}: kani::stub")
    return found


def check_package(package: str) -> CheckResult:
    req = KANI_PACKAGES.get(package)
    if req is None:
        return CheckResult(False, "missing", (f"package {package!r} has no registered Kani requirements",), {})
    trust = _trust_items(WORKSPACE_ROOT / req.source_root)
    if trust:
        return CheckResult(False, "trust", tuple(f"unauthorized Kani stub: {item}" for item in trust), {})
    with tempfile.TemporaryDirectory(prefix="kani-report-") as tmp:
        report = Path(tmp) / "kani.json"
        started = dt.datetime.now(dt.timezone.utc)
        command = ["cargo", "kani", "-p", package, "-Z", "unstable-options", "--export-json", str(report)]
        try:
            proc = subprocess.run(command, cwd=WORKSPACE_ROOT, capture_output=True, text=True, timeout=TIMEOUT, check=False)
        except FileNotFoundError:
            return CheckResult(False, "tool-missing", ("tool missing: cargo is not available; install Cargo and Kani",), {})
        except subprocess.TimeoutExpired:
            return CheckResult(False, "incomplete", (f"Kani timed out after {TIMEOUT}s",), {})
        if _missing_tool(proc.stderr, proc.returncode):
            return CheckResult(False, "tool-missing", (f"tool missing: cargo kani / kani {KANI_VERSION}",), {})
        if not report.is_file():
            return CheckResult(False, "incomplete", (f"Kani exited with status {proc.returncode} without a JSON report",), {})
        try:
            data = json.loads(report.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            return CheckResult(False, "incomplete", (f"Kani JSON report is incomplete or unreadable: {error}",), {})
    ev = evaluate_report(data, req, started)
    if proc.returncode != 0 and not any(cat in {"counterexample", "incomplete", "unproved"} for cat, _ in ev.findings):
        ev.add("unproved" if proc.returncode == 1 else "incomplete", f"Kani exited with status {proc.returncode}")
    if ev.findings:
        return CheckResult(False, _category(ev.findings), tuple(m for _, m in ev.findings), {**ev.summary, "stderr": proc.stderr})
    try:
        rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=WORKSPACE_ROOT, text=True).strip()
        if subprocess.check_output(["git", "status", "--porcelain"], cwd=WORKSPACE_ROOT, text=True).strip():
            rev += " (dirty)"
    except (OSError, subprocess.CalledProcessError):
        rev = "unknown"
    ev.summary["source_revision"] = rev
    return CheckResult(True, "success", (), ev.summary)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-p", "--package", required=True)
    args = parser.parse_args(argv)
    result = check_package(args.package)
    if not result.ok:
        print(f"KANI_CHECK_FAILED [{result.category}] package={args.package}", file=sys.stderr)
        for msg in result.messages:
            print(f"  {result.category}: {msg}", file=sys.stderr)
        stderr = str(result.summary.get("stderr") or "").strip()
        if stderr:
            print("Kani stderr (tail):", file=sys.stderr)
            print("\n".join(stderr.splitlines()[-8:]), file=sys.stderr)
        return 1
    s = result.summary
    print(f"KANI_CHECK_PASSED package={args.package}")
    print(f"  source: {s.get('source_revision', 'unknown')}")
    t = s.get("tools", {})
    print(f"  tools: kani={t.get('kani')} cbmc={t.get('cbmc')} rustc={t.get('rustc')}")
    print(f"  target: {s.get('target')} (64-bit usize)")
    print(f"  observed: build_mode={s.get('build_mode')} solver={','.join(s.get('solvers', []))} object_bits={','.join(map(str, s.get('object_bits', [])))}")
    print(f"  command_features: {s.get('command_features')}")
    print(f"  coverage: enabled={s.get('coverage_enabled')} (source unwind bounds checked from harness metadata)")
    print(f"  harnesses: {s.get('harnesses')} successful / {s.get('required')} required")
    for item in s.get("harness_specs", []):
        unwind = item.get("unwind")
        text = f"source:{unwind}" if unwind is not None else "default"
        covers = ",".join(item.get("covers", [])) or "-"
        print(f"    {item['name']}: unwind={text}, covers={covers}, solver={','.join(s.get('solvers', []))}")
    print(f"  properties: {s.get('passed')} passed of {s.get('checks')} checks; {s.get('covers_satisfied')} of {s.get('covers')} covers satisfied")
    print("  trust: no kani::stub annotations in package sources")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
