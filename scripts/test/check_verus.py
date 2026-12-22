#!/usr/bin/env python3
"""Run Verus once for a package and validate reviewed single-gap properties.

Proof-note and target checks are automated evidence of what the verifier reported. They do not
replace human review of the mathematical specifications and their binding to production contracts.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
VERUS_VERSION = "0.2026.12.20.7c69201"
VERUS_COMMIT = "7c69201dc9760da87be2306d74fc2f281a4fbf50"
Z3_VERSION = "4.16.0"
VSTD_VERSION = "0.0.0-2026-12-20-0236"
RUST_TOOLCHAIN = "1.100.1"
PLATFORM = ("linux", "x86_64")
TIMEOUT = 3600


@dataclass(frozen=True)
class PropertyRequirement:
    name: str
    proof_note: str
    production_functions: tuple[str, ...]
    proof_entries: tuple[str, ...]


@dataclass(frozen=True)
class PackageRequirements:
    package: str
    crate_name: str
    source_root: str
    properties: tuple[PropertyRequirement, ...]


def _search_props() -> tuple[PropertyRequirement, ...]:
    prefix = "ax_memory_set::gaps::verification::"
    return (
        PropertyRequirement(
            "gap_search_request_validation",
            "gap_search_request_validation",
            ("GapSearch::new",),
            (
                prefix + "gap_search_new_accepts_exactly_valid_requests",
                prefix + "request_is_valid",
                "ax_memory_set::gaps::search::is_power_of_two",
            ),
        ),
        PropertyRequirement(
            "gap_search_returns_lowest_candidate",
            "gap_search_returns_lowest_candidate",
            ("GapSearch::in_gap",),
            (
                prefix + "gap_search_returns_lowest_candidate",
                prefix + "in_gap_candidate",
                prefix + "lemma_next_multiple_props",
            ),
        ),
        PropertyRequirement(
            "gap_search_none_implies_no_candidate",
            "gap_search_none_implies_no_candidate",
            ("GapSearch::in_gap",),
            (prefix + "gap_search_none_implies_no_candidate", prefix + "in_gap_candidate"),
        ),
    )


VERUS_PACKAGES = {
    "ax-memory-set": PackageRequirements(
        "ax-memory-set", "ax_memory_set", "memory/memory_set", _search_props()
    ),
}

TRUST_PATTERNS = tuple(
    (label, re.compile(pattern))
    for label, pattern in (
        ("verus::trusted", r"\bverus::trusted\b"),
        ("verus_verify(external_body)", r"\bverus_verify\s*\([^)]*\bexternal_body\b"),
        ("verus_verify(external_type_specification)", r"\bverus_verify\s*\([^)]*\bexternal_type_specification\b"),
        ("verifier(external_body)", r"\bverifier\s*\([^)]*\bexternal_body\b"),
        ("verifier::external_body", r"\bverifier::external_body\b"),
        ("verifier::external_fn_specification", r"\bverifier::external_fn_specification\b"),
        ("verifier::external_type_specification", r"\bverifier::external_type_specification\b"),
        ("assume_specification", r"\bassume_specification\b"),
        ("verifier::assume_termination", r"\bverifier::assume_termination\b"),
        ("verifier::assume_external_impl", r"\bverifier::assume_external_impl\b"),
        ("verifier::assume_compatibility_with_trait_spec", r"\bverifier::assume_compatibility_with_trait_spec\b"),
        ("verifier::assume_unsupported_attributes", r"\bverifier::assume_unsupported_attributes\b"),
        ("assume statement", r"\bassume\s*\("),
        ("admit statement", r"\badmit\s*\("),
    )
)
EXCLUSION_PATTERNS = tuple(
    (label, re.compile(pattern))
    for label, pattern in (
        ("verifier::external", r"\bverifier::external\b"),
        ("verus_verify(external)", r"\bverus_verify\s*\([^)]*\bexternal\b"),
        ("verifier(external)", r"\bverifier\s*\([^)]*\bexternal\b"),
    )
)
INCOMPLETE_MARKERS = (
    "timeout", "timed out", "time limit", "rlimit", "resource limit", "out of memory",
    "killed", "interrupted", "unsupported", "not supported", "not currently supported",
    "vir error", "internal error", "did not finish",
)
COUNTEREXAMPLE_MARKERS = (
    "assertion failed", "postcondition not satisfied", "failed this postcondition",
    "precondition not satisfied", "invariant not satisfied", "arithmetic overflow",
    "index out of bounds", "failed proof", "counterexample",
)
COMPILE_ERROR_MARKERS = ("could not compile", "error: expected", "mismatched types")


@dataclass
class Evaluation:
    findings: list[tuple[str, str]]
    details: dict[str, Any]

    def __init__(self) -> None:
        self.findings = []
        self.details = {}

    def add(self, category: str, message: str) -> None:
        self.findings.append((category, message))


@dataclass(frozen=True)
class CheckResult:
    ok: bool
    category: str
    messages: tuple[str, ...]
    details: dict[str, Any]


def _matches(report_name: str, required: str) -> bool:
    stripped = re.sub(r"<[^>]*>", "", report_name)
    return any(
        name == required or name.endswith("::" + required)
        for name in (report_name, stripped)
    )


def _mask_rust_literals_and_comments(text: str) -> str:
    """Blank comments and string/char literals while preserving line positions."""
    chars = list(text)
    size = len(text)

    def blank(start: int, end: int) -> None:
        for index in range(start, end):
            if chars[index] not in "\r\n":
                chars[index] = " "

    index = 0
    while index < size:
        if text.startswith("//", index):
            end = text.find("\n", index)
            end = size if end == -1 else end
            blank(index, end)
            index = end
            continue
        if text.startswith("/*", index):
            depth, end = 1, index + 2
            while end < size and depth:
                if text.startswith("/*", end):
                    depth += 1
                    end += 2
                elif text.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            blank(index, end)
            index = end
            continue
        if text[index] == '"':
            end = index + 1
            while end < size:
                if text[end] == "\\":
                    end += 2
                elif text[end] == '"':
                    end += 1
                    break
                else:
                    end += 1
            blank(index, end)
            index = end
            continue
        if text[index] == "'":
            char_literal = re.match(
                r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\r\n])'",
                text[index:],
            )
            if char_literal:
                end = index + char_literal.end()
                blank(index, end)
                index = end
            else:
                index += 1
            continue
        if text[index] in "rbc" and (
            index == 0 or not (text[index - 1].isalnum() or text[index - 1] == "_")
        ):
            for prefix in ("br", "rb", "cr", "r"):
                if text.startswith(prefix, index):
                    cursor = index + len(prefix)
                    hashes = 0
                    while cursor < size and text[cursor] == "#":
                        hashes += 1
                        cursor += 1
                    if cursor < size and text[cursor] == '"':
                        closing = '"' + "#" * hashes
                        end = text.find(closing, cursor + 1)
                        end = size if end == -1 else end + len(closing)
                        blank(index, end)
                        index = end
                        break
            else:
                index += 1
            continue
        index += 1
    return "".join(chars)


def scan_verus_boundaries(package_root: Path) -> tuple[list[str], list[str]]:
    trust: list[str] = []
    exclusions: list[str] = []
    source = package_root / "src"
    for path in sorted(source.rglob("*.rs")) if source.is_dir() else []:
        try:
            text = _mask_rust_literals_and_comments(path.read_text(encoding="utf-8"))
        except OSError:
            continue
        try:
            relative = path.relative_to(WORKSPACE_ROOT)
        except ValueError:
            relative = path
        for number, line in enumerate(text.splitlines(), 1):
            for label, pattern in TRUST_PATTERNS:
                if pattern.search(line):
                    trust.append(f"{relative}:{number}: {label}")
            for label, pattern in EXCLUSION_PATTERNS:
                if pattern.search(line):
                    exclusions.append(f"{relative}:{number}: {label}")
    return trust, exclusions


def scan_trust_items(package_root: Path) -> list[str]:
    return scan_verus_boundaries(package_root)[0]


def scan_explicit_exclusions(package_root: Path) -> list[str]:
    return scan_verus_boundaries(package_root)[1]


def _json_documents_and_remainder(text: str) -> tuple[list[dict[str, Any]], str]:
    docs, decoder, pos = [], json.JSONDecoder(), 0
    remainder = []
    last = 0
    while (start := text.find("{", pos)) != -1:
        try:
            value, end = decoder.raw_decode(text, start)
        except json.JSONDecodeError:
            pos = start + 1
            continue
        if isinstance(value, dict):
            docs.append(value)
            remainder.append(text[last:start])
            last = end
        pos = end
    remainder.append(text[last:])
    return docs, "".join(remainder)


def parse_json_documents(text: str) -> list[dict[str, Any]]:
    return _json_documents_and_remainder(text)[0]


def classify_verus_diagnostics(text: str) -> tuple[str | None, str]:
    if not text.strip():
        return None, ""
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    for category, markers in (
        ("incomplete", INCOMPLETE_MARKERS),
        ("counterexample", COUNTEREXAMPLE_MARKERS),
        ("unproved", COMPILE_ERROR_MARKERS),
    ):
        for line in lines:
            if any(marker in line.lower() for marker in markers):
                return category, line
    return None, ""


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _validate_metadata(doc: dict[str, Any], ev: Evaluation) -> None:
    verus = doc.get("verus")
    if not isinstance(verus, dict):
        ev.add("invalid", "Verus report does not record tool versions")
        return
    if verus.get("version") != VERUS_VERSION:
        ev.add("invalid", f"Verus version mismatch: {verus.get('version')!r}")
    if verus.get("commit") != VERUS_COMMIT:
        ev.add("invalid", f"Verus commit mismatch: {verus.get('commit')!r}")
    if not isinstance(verus.get("toolchain"), str) or RUST_TOOLCHAIN not in verus["toolchain"]:
        ev.add("invalid", f"Verus toolchain mismatch: {verus.get('toolchain')!r}")
    platform = verus.get("platform")
    if not isinstance(platform, dict) or (platform.get("os"), platform.get("arch")) != PLATFORM:
        ev.add("invalid", f"Verus platform mismatch: {platform!r}")
    if verus.get("profile") != "release":
        ev.add("invalid", f"Verus profile is {verus.get('profile')!r}, expected release")


def evaluate_verus_documents(
    documents: list[dict[str, Any]],
    req: PackageRequirements,
    trust_items: list[str],
    diagnostics: str = "",
    exclusions: list[str] | None = None,
) -> Evaluation:
    ev = Evaluation()
    exclusions = exclusions or []
    for item in trust_items:
        ev.add("trust", f"unauthorized explicit trust: {item}")
    reports = [
        d for d in documents
        if isinstance(d.get("verification-results"), dict) or isinstance(d.get("func-details"), dict)
    ]
    if not reports:
        ev.add("incomplete", "Verus produced no machine-readable verification-results document")
        return ev
    verified_sum = 0
    merged: dict[str, Any] = {}
    full_crate = False
    failure_cats: set[str] = set()
    for doc in reports:
        _validate_metadata(doc, ev)
        results = doc.get("verification-results")
        if not isinstance(results, dict):
            ev.add("incomplete", "Verus report lacks verification-results")
            continue
        if results.get("encountered-vir-error") is True:
            ev.add("incomplete", "Verus encountered a VIR error")
            failure_cats.add("incomplete")
        success, errors, verified = results.get("success"), results.get("errors"), results.get("verified")
        for field in (
            "success",
            "errors",
            "verified",
            "encountered-error",
            "encountered-vir-error",
            "is-verifying-entire-crate",
        ):
            if field not in results:
                ev.add("invalid", f"Verus verification-results is missing {field!r}")
        if _is_int(verified) and verified > 0:
            verified_sum += verified
        if success is True:
            if not _is_int(errors) or errors != 0:
                ev.add("unproved", f"Verus reported {errors} verification errors")
                failure_cats.add("unproved")
            if results.get("encountered-error") is not False:
                ev.add("unproved", "Verus success report has encountered-error")
                failure_cats.add("unproved")
            if results.get("encountered-vir-error") is not False:
                ev.add("incomplete", "Verus success report has encountered-vir-error")
                failure_cats.add("incomplete")
            if not _is_int(verified) or verified <= 0:
                ev.add("incomplete", f"Verus lacks a positive verified function count: {verified!r}")
                failure_cats.add("incomplete")
        elif not _is_int(errors) or errors < 0:
            ev.add("incomplete", f"Verus failure report lacks valid errors count: {errors!r}")
            failure_cats.add("incomplete")
        if results.get("is-verifying-entire-crate") is True:
            full_crate = True
        elif "is-verifying-entire-crate" in results:
            ev.add("incomplete", "Verus did not verify the entire crate (focus/partial rejected)")
            failure_cats.add("incomplete")
        details = doc.get("func-details")
        if isinstance(details, dict):
            merged.update(details)
        elif "func-details" in doc:
            ev.add("invalid", "Verus func-details is malformed")
        else:
            ev.add("incomplete", "Verus report lacks func-details")
    if not full_crate:
        ev.add("incomplete", "no complete crate verification document was reported")
    if verified_sum == 0 and not failure_cats:
        ev.add("incomplete", "Verus verified no functions")
    if not merged and not failure_cats:
        ev.add("incomplete", "Verus func-details is empty; summary/model-only output rejected")

    failed_notes: list[tuple[str, str]] = []
    for name, details in merged.items():
        if not isinstance(details, dict):
            ev.add("invalid", f"func-details entry {name} is malformed")
            continue
        notes = details.get("failed_proof_notes")
        if notes is not None and not isinstance(notes, list):
            ev.add("invalid", f"{name}: failed_proof_notes is malformed")
        elif isinstance(notes, list):
            for note in notes:
                if not isinstance(note, str) or not note.strip():
                    ev.add("invalid", f"{name}: malformed failed proof note")
                else:
                    failed_notes.append((name, note))
        obligations = details.get("obligation_proof_notes")
        if obligations is not None and (
            not isinstance(obligations, list)
            or any(not isinstance(note, str) or not note.strip() for note in obligations)
        ):
            ev.add("invalid", f"{name}: obligation_proof_notes is malformed")

    diagnostic_category, diagnostic_line = classify_verus_diagnostics(diagnostics)
    if diagnostic_category:
        ev.add(diagnostic_category, f"Verus diagnostic: {diagnostic_line}")
        failure_cats.add(diagnostic_category)
    for name, note in failed_notes:
        category = (
            diagnostic_category
            if diagnostic_category in {"counterexample", "incomplete", "unproved"}
            else "unproved"
        )
        ev.add(category, f"{name}: failed proof obligation note {note!r}")
        failure_cats.add(category)

    if not failure_cats & {"counterexample", "incomplete", "unproved"}:
        for doc in reports:
            results = doc.get("verification-results")
            if isinstance(results, dict) and results.get("success") is not True:
                errors = results.get("errors")
                message = (
                    f"Verus reported {errors} errors without a confirmed counterexample"
                    if isinstance(errors, int) and errors > 0
                    else "Verus verification did not complete successfully"
                )
                ev.add("unproved", message)
                break

    property_statuses = []
    total = missing = 0
    for prop in req.properties:
        miss_prod = [n for n in prop.production_functions if not any(_matches(k, n) for k in merged)]
        miss_proof = [n for n in prop.proof_entries if not any(_matches(k, n) for k in merged)]
        total += len(prop.production_functions) + len(prop.proof_entries) + 1
        missing += len(miss_prod) + len(miss_proof)
        for name in miss_prod:
            ev.add("missing", f"{prop.name}: production function missing: {name}")
        for name in miss_proof:
            ev.add("missing", f"{prop.name}: proof entry missing: {name}")
        note_present = not miss_prod
        for function_name in prop.production_functions:
            matching = [
                merged[key]
                for key in merged
                if _matches(key, function_name) and isinstance(merged[key], dict)
            ]
            if not matching:
                continue
            if not any(
                prop.proof_note in details.get("obligation_proof_notes", [])
                if isinstance(details.get("obligation_proof_notes"), list)
                else False
                for details in matching
            ):
                note_present = False
                ev.add(
                    "missing",
                    f"{prop.name}: proof obligation note {prop.proof_note!r} missing from {function_name}",
                )
        if not note_present:
            missing += 1
        property_statuses.append(
            {
                "name": prop.name,
                "proof_note": prop.proof_note,
                "production": list(prop.production_functions),
                "proof_entries": list(prop.proof_entries),
                "present": not miss_prod and not miss_proof and note_present,
            }
        )
    ev.details = {
        "verus": VERUS_VERSION, "z3": Z3_VERSION, "vstd": VSTD_VERSION,
        "rust_toolchain": RUST_TOOLCHAIN, "platform": f"{PLATFORM[0]}_{PLATFORM[1]}",
        "verified": verified_sum, "properties": property_statuses,
        "required_entries": total, "missing_entries": missing,
        "trust_items": len(trust_items), "documents": len(reports),
        "exclusions": len(exclusions), "exclusion_sites": exclusions,
    }
    return ev


def _category(findings: list[tuple[str, str]]) -> str:
    cats = {category for category, _ in findings}
    for name in ("counterexample", "incomplete", "unproved", "trust", "invalid", "missing"):
        if name in cats:
            return name
    return "invalid"


def _missing_tool(stderr: str) -> bool:
    low = stderr.lower()
    return (
        any(marker in low for marker in ("no such command: `verus`", "no such command: verus", "no such subcommand: verus", "cargo-verus"))
        and any(marker in low for marker in ("not found", "no such", "missing", "required rust toolchain"))
    ) or any(marker in low for marker in ("verus: required rust toolchain", "verus: command not found", "could not find `verus`"))


def check_package(package: str) -> CheckResult:
    req = VERUS_PACKAGES.get(package)
    if req is None:
        return CheckResult(False, "missing", (f"package {package!r} has no registered Verus requirements",), {})
    root = WORKSPACE_ROOT / req.source_root
    trust, exclusions = scan_verus_boundaries(root)
    command = [
        "cargo", "verus", "verify", "-p", req.package, "--features", "verus",
        "--fwd-verus-args-to", "roots", "--", "--no-cheating", "--output-json",
    ]
    env = os.environ.copy()
    env["RUSTUP_TOOLCHAIN"] = f"{RUST_TOOLCHAIN}-x86_64-unknown-linux-gnu"
    try:
        proc = subprocess.run(command, cwd=WORKSPACE_ROOT, env=env, capture_output=True, text=True, timeout=TIMEOUT, check=False)
    except FileNotFoundError:
        return CheckResult(False, "tool-missing", ("tool missing: cargo is not available; install Cargo and Verus",), {})
    except subprocess.TimeoutExpired:
        return CheckResult(False, "incomplete", (f"Verus timed out after {TIMEOUT}s",), {})
    if _missing_tool(proc.stderr):
        return CheckResult(False, "tool-missing", (f"tool missing: cargo verus / verus {VERUS_VERSION}",), {})
    docs, stdout_remainder = _json_documents_and_remainder(proc.stdout)
    diagnostics = stdout_remainder + "\n" + proc.stderr
    if not docs:
        ev = Evaluation()
        ev.add("incomplete", "Verus produced no parseable JSON verification results")
        return CheckResult(False, _category(ev.findings), tuple(m for _, m in ev.findings), {"stderr": proc.stderr})
    ev = evaluate_verus_documents(docs, req, trust, diagnostics, exclusions)
    if proc.returncode != 0 and not any(cat in {"counterexample", "incomplete", "unproved"} for cat, _ in ev.findings):
        ev.add("unproved" if proc.returncode == 101 else "incomplete", f"cargo verus exited with status {proc.returncode}")
    if ev.findings:
        return CheckResult(False, _category(ev.findings), tuple(m for _, m in ev.findings), {**ev.details, "stderr": proc.stderr})
    try:
        rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=WORKSPACE_ROOT, text=True).strip()
        if subprocess.check_output(["git", "status", "--porcelain"], cwd=WORKSPACE_ROOT, text=True).strip():
            rev += " (dirty)"
    except (OSError, subprocess.CalledProcessError):
        rev = "unknown"
    ev.details["source_revision"] = rev
    return CheckResult(True, "success", (), ev.details)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-p", "--package", required=True)
    args = parser.parse_args(argv)
    result = check_package(args.package)
    if not result.ok:
        print(f"VERUS_CHECK_FAILED [{result.category}] package={args.package}", file=sys.stderr)
        for msg in result.messages:
            print(f"  {result.category}: {msg}", file=sys.stderr)
        stderr = str(result.details.get("stderr") or "").strip()
        if stderr:
            print("Verus stderr (tail):", file=sys.stderr)
            print("\n".join(stderr.splitlines()[-12:]), file=sys.stderr)
        return 1
    d = result.details
    print(f"VERUS_CHECK_PASSED package={args.package}")
    print(f"  source: {d.get('source_revision', 'unknown')}")
    print(f"  tools: verus={d.get('verus')} z3={d.get('z3')} vstd={d.get('vstd')} rust={d.get('rust_toolchain')}")
    print(f"  target: {d.get('platform')} (64-bit usize)")
    print("  features: verus, vstd(alloc; default std disabled)")
    print("  method: Verus SMT proofs with --no-cheating; entire crate request")
    print("  domain: 64-bit usize; reviewed contracts bound in production source")
    print("  scope: single-gap search properties only; tree/index updates are not claimed")
    print(f"  verification: entire crate, {d.get('verified')} verified functions, 0 errors")
    total, missing = d.get("required_entries", 0), d.get("missing_entries", 0)
    print(f"  targets: {total - missing} of {total} required functions/proof entries present")
    for prop in d.get("properties", []):
        state = "bound" if prop.get("present") else "missing"
        print(
            f"    property {prop['name']}: {state} (proof_note={prop['proof_note']}; "
            f"production={', '.join(prop['production'])}; proofs={', '.join(prop['proof_entries'])})"
        )
    print(f"  trust: {d.get('trust_items')} explicit trust/assumption sites; approved list is empty")
    print(f"  exclusions: {d.get('exclusions')} explicit exclusion site(s) recorded outside proved scope")
    for site in d.get("exclusion_sites", []):
        print(f"    exclusion: {site}")
    print("  note: proof_note presence identifies obligations; mathematical specs remain under manual review")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
