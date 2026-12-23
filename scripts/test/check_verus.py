#!/usr/bin/env python3
"""Verify one package against its reviewed Verus obligations.

Proof notes identify obligations in the verifier's output. They cannot replace
review of the mathematical specifications and the production contracts.
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from _verification import Run, run_check, rust_sources, unique_fields
from _verification_manifest import TARGET, VERUS_TOOLCHAIN, CheckError, PackageRequirements
from _verification_rust import mask_rust_literals_and_comments

VERUS_VERSION = "0.2026.12.20.7c69201"
VERUS_COMMIT = "7c69201dc9760da87be2306d74fc2f281a4fbf50"
Z3_VERSION = "4.16.0"
PLATFORM = {"os": "linux", "arch": "x86_64"}

# Scan across whitespace (including masked comments and line breaks). Match
# assume/admit themselves, not just a whitelist of known Verus qualifiers.
_BOUNDARY = re.compile(
    r"\b(?:(?P<owner>\w+)\s*::\s*|(?P<attr>verus_verify|verifier)\s*\(\s*)?"
    r"(?P<item>assume|admit|axiom|trusted|assume_specification|assume_termination|"
    r"assume_external_impl|assume_compatibility_with_trait_spec|assume_unsupported_attributes|"
    r"externals_available_without_declaration|external_body|external_fn_specification|"
    r"external_type_specification|external)\b"
)
_ATTRS = r"(?:#\s*\[[^\[\]]*\]\s*)*"
_INNER_ATTRS = re.compile(r"(?:#\s*!\s*\[[^\[\]]*\]\s*)+")
_PRIVATE_MOD = re.compile(_ATTRS + r"mod\s+(\w+)")
_PRIVATE_FN = re.compile(_ATTRS + r"fn\s+\w+\s*\(\s*\)")
_CFG_KANI = re.compile(r"#\s*\[\s*cfg\s*\(\s*kani\s*\)\s*\]")
_KANI_PROOF = re.compile(r"#\s*\[\s*kani\s*::\s*proof\s*\]")
_DELIMITER = re.compile(r"[{};()\[\]]")
_GENERIC_SEPARATOR = re.compile(r"\s*[,>]")
_CONST_ARGUMENT = re.compile(r"[<,=]\s*\Z")
_TYPE_MACRO = re.compile(r"\w\s*!\s*\Z")
_FUNCTION = re.compile(r"\bfn\b")
_EXCLUDED_FN = re.compile(
    r"\s*,?\s*\)*\s*\]\s*" + _ATTRS + r"(?:pub(?:\s*\([^)]*\))?\s+)?"
    r"(?:(?:const|async|unsafe|extern)\s+)*fn\s+(\w+)\b"
)


def _module(path: Path) -> tuple[str, ...]:
    if path.name == "mod.rs" or path == Path("lib.rs") or path == Path("main.rs"):
        return path.parent.parts
    return path.with_suffix("").parts


def _enclosing_items(text: str, offset: int) -> list[str]:
    """Return the headers of enclosing blocks, from outermost to innermost."""
    blocks = []
    start = depth = 0
    for token in _DELIMITER.finditer(text, 0, offset):
        mark = token[0]
        if mark in "([":
            depth += 1
        elif mark in ")]":
            depth -= 1
        elif mark == "{":
            blocks.append((start, token.start(), depth))
            start, depth = token.end(), 0
        elif mark == "}" and blocks:
            outer, opening, depth = blocks.pop()
            # Keep braced type macros and const arguments in a function signature.
            # A comma alone may instead separate two unrelated match arms.
            in_signature = _FUNCTION.search(text, outer, opening) and (
                _TYPE_MACRO.search(text, outer, opening)
                or (_CONST_ARGUMENT.search(text, outer, opening) and _GENERIC_SEPARATOR.match(text, token.end()))
            )
            start = outer if depth or in_signature else token.end()
        elif mark == ";" and depth == 0:
            # A semicolon inside e.g. a [u8; 4] return type is not an item boundary.
            start = token.end()
    return [text[left:right].strip() for left, right, _ in blocks]


def _excluded_target(text: str, match: re.Match, module: tuple[str, ...]) -> str:
    # Only bind a direct function attribute in an unambiguous module/impl.
    # An exclusion on a whole type, module, macro, etc. cannot be authorized
    # by a declaration for a function with a similar name.
    function = _EXCLUDED_FN.match(text, match.end())
    if not function:
        return "<unknown>"
    for header in _enclosing_items(text, match.start()):
        scope = re.fullmatch(_ATTRS + r"(?:impl|mod)\s+(\w+)", header)
        if not scope:
            return "<unknown>"
        module += (scope[1],)
    return "::".join((*module, function[1]))


def _kani_proof(text: str, match: re.Match) -> list[str] | None:
    """Only recognize the exact Kani spelling in a private proof function."""
    if match["owner"] != "kani" or not re.match(r"\s*\(", text[match.end():]):
        return None
    if text[:match.start()].rstrip().endswith(("::", ".", "#")):
        return None
    if re.search(r"\b(?:as|mod)\s+kani\b|\buse\s+[^;]*::\s*kani\b", text):
        return None
    headers = _enclosing_items(text, match.start())
    if headers and (inner := _INNER_ATTRS.match(headers[0])):
        headers[0] = headers[0][inner.end():]
    for index, header in enumerate(headers):
        if _PRIVATE_MOD.fullmatch(header):
            continue
        if not _PRIVATE_FN.fullmatch(header) or not _KANI_PROOF.search(header):
            return None
        # Control-flow and closure blocks belong to this proof, but a nested
        # function, module or macro definition must not inherit its exemption.
        if any(re.search(r"\b(?:fn|mod|impl|trait|macro|macro_rules)\b", block)
               for block in headers[index + 1:]):
            return None
        return headers[:index + 1]
    return None


def scan_verus_boundaries(package_root: Path) -> tuple[list[str], list[str]]:
    trust, exclusions = [], []
    # A private out-of-line Kani module may be declared after its file is
    # visited. Keep only the declarations and candidate sites, not whole files.
    gates: dict[tuple[str, ...], bool] = {}
    pending = []
    try:
        for path in rust_sources(package_root):
            relative = path.relative_to(package_root)
            module = _module(path.relative_to(package_root / "src"))
            text = mask_rust_literals_and_comments(path.read_text(encoding="utf-8"))
            # Out-of-tree or multiply imported source cannot be audited by the
            # default Rust module layout, even when no Kani proof is present.
            if re.search(r"\binclude\s*!|#\s*!?\s*\[[^\]]*\bpath\s*=", text):
                raise CheckError("incomplete", f"cannot resolve include! or path override in {relative}")
            for declaration in re.finditer(r"\bmod\s+(\w+)\s*;", text):
                start = declaration.start()
                if text.count("{", 0, start) != text.count("}", 0, start):
                    continue
                previous = max(text.rfind(c, 0, start) for c in ";}")
                header = text[previous + 1:declaration.end() - 1].strip()
                # Leading inner attributes do not gate the following item, but
                # must still be inspected for trust sites in the full text.
                if inner := _INNER_ATTRS.match(header):
                    header = header[inner.end():]
                target = (*module, declaration[1])
                gates[target] = (
                    target not in gates and _PRIVATE_MOD.fullmatch(header) is not None
                    and _CFG_KANI.search(header) is not None
                )
            for match in _BOUNDARY.finditer(text):
                item, owner, attr = match["item"], match["owner"], match["attr"]
                if item in ("external", "trusted") and not owner and not attr:
                    # These are ordinary field/function names outside attributes.
                    prefix = text[text.rfind("[", 0, match.start()) + 1:match.start()]
                    wrapper = re.search(r"\b(verus_verify|verifier)\s*\([^)]*$", prefix)
                    if wrapper:
                        attr = wrapper[1]
                    elif not re.search(r"#\s*!?\s*\[\s*$", text[:match.start()]):
                        continue
                label = f"{attr}({item})" if attr else f"{owner}::{item}" if owner else item
                line = text.count("\n", 0, match.start()) + 1
                site = f"{relative}:{line}: {label}"
                if item == "external" and (attr or owner == "verifier"):
                    exclusions.append(f"{site} -> {_excluded_target(text, match, module)}")
                elif item == "assume" and (headers := _kani_proof(text, match)):
                    if not any(_CFG_KANI.search(header) for header in headers):
                        pending.append((module, site))
                else:
                    trust.append(site)
    except (OSError, UnicodeError) as exc:
        raise CheckError("incomplete", f"cannot audit Rust source under {package_root}: {exc}") from exc
    trust.extend(site for module, site in pending if not gates.get(module))
    return trust, exclusions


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
    findings: list[tuple[str, str]] = field(default_factory=list)
    details: dict[str, Any] = field(default_factory=dict)

    def add(self, category: str, message: str) -> None:
        self.findings.append((category, message))


def classify_verus_diagnostics(text: str) -> tuple[str | None, str]:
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


def _validate_metadata(doc: dict[str, Any], ev: Evaluation) -> None:
    verus = doc.get("verus")
    if not isinstance(verus, dict):
        ev.add("invalid", "Verus report does not record tool versions")
        return
    ev.details["verus"] = verus
    for key, expected in (("version", VERUS_VERSION), ("commit", VERUS_COMMIT),
                          ("platform", PLATFORM), ("profile", "release")):
        if verus.get(key) != expected:
            ev.add("invalid", f"Verus {key} mismatch: {verus.get(key)!r}, expected {expected!r}")
    toolchain = f"{VERUS_TOOLCHAIN}-{TARGET}"
    if verus.get("toolchain") not in (toolchain, toolchain + " (overridden by environment variable RUSTUP_TOOLCHAIN)"):
        ev.add("invalid", f"Verus toolchain mismatch: {verus.get('toolchain')!r}, expected {toolchain}")


def _validate_results(doc: dict[str, Any], ev: Evaluation, diagnostic: str | None) -> None:
    results = doc.get("verification-results")
    if not isinstance(results, dict):
        ev.add("incomplete", "Verus report lacks verification-results")
        return
    ev.details["verification_results"] = results
    for key in ("success", "encountered-error", "encountered-vir-error", "is-verifying-entire-crate"):
        if type(results.get(key)) is not bool:
            ev.add("invalid", f"Verus verification-results is missing a boolean {key!r}")
    for key in ("errors", "verified"):
        if type(results.get(key)) is not int or results[key] < 0:
            ev.add("invalid", f"invalid Verus {key} count: {results.get(key)!r}")
    if results.get("encountered-vir-error") is True:
        ev.add("incomplete", "Verus encountered a VIR error")
    if results.get("is-verifying-entire-crate") is not True:
        ev.add("incomplete", "Verus did not verify the entire crate (focus/partial rejected)")
    if results.get("success") is True and results.get("verified") == 0:
        ev.add("incomplete", "Verus verified no functions")
    if (results.get("success") is not True or results.get("errors") != 0
            or results.get("encountered-error") is not False) and not diagnostic:
        ev.add("unproved", f"Verus did not report success with zero errors: {results}")


def _function_evidence(doc: dict[str, Any], req: PackageRequirements, ev: Evaluation,
                       diagnostic: str | None) -> dict[str, dict]:
    details = doc.get("func-details")
    if not isinstance(details, dict) or not details:
        ev.add("incomplete", "Verus report lacks nonempty func-details; summary/model-only output rejected")
        return {}
    observed = {}
    for name, evidence in details.items():
        if not isinstance(name, str) or not name.strip() or not isinstance(evidence, dict):
            ev.add("invalid", f"malformed func-details entry: {name!r}")
            continue
        for field_name in ("obligation_proof_notes", "failed_proof_notes"):
            notes = evidence.get(field_name)
            if not isinstance(notes, list) or not all(isinstance(note, str) and note.strip() for note in notes):
                ev.add("invalid", f"{name}: missing or malformed {field_name}")
                break
        else:
            # A root document also describes functions imported from vstd,
            # core and dependencies. They cannot stand in for a local target.
            if name.startswith(req.crate_name + "::"):
                observed[name] = evidence
            for note in evidence["failed_proof_notes"]:
                ev.add(diagnostic or "unproved", f"{name}: failed proof obligation note {note!r}")
    return observed


def evaluate_verus_documents(
    documents: list[dict[str, Any]],
    req: PackageRequirements,
    trust_items: list[str],
    diagnostics: str = "",
    exclusions: list[str] | None = None,
) -> Evaluation:
    ev = Evaluation()
    exclusions = exclusions or []
    ev.details.update(documents=len(documents), trust_items=len(trust_items), trust_sites=trust_items,
                      exclusions=len(exclusions), exclusion_sites=exclusions)
    diagnostic, line = classify_verus_diagnostics(diagnostics)
    if diagnostic:
        ev.add(diagnostic, f"Verus diagnostic: {line}")
    for site in trust_items:
        ev.add("trust", f"unauthorized explicit trust: {site}")
    for site in exclusions:
        target = site.partition(" -> ")[2]
        if not target or target == "<unknown>" or f"{req.crate_name}::{target}" not in req.exclusions:
            ev.add("trust", f"unauthorized or unresolved Verus exclusion: {site}")

    # Only the selected root receives --output-json. Never assemble a proof
    # from the counts, functions or obligations of different documents.
    functions = {}
    if len(documents) != 1 or not isinstance(documents[0], dict):
        ev.add("incomplete", f"expected exactly one Verus root report, got {len(documents)}")
    else:
        doc = documents[0]
        _validate_metadata(doc, ev)
        _validate_results(doc, ev, diagnostic)
        functions = _function_evidence(doc, req, ev, diagnostic)

    report_valid = not ev.findings
    properties = []
    required = missing = 0
    for prop in req.properties:
        production, proofs = [], []
        obligations, failed = {}, {}
        before = missing
        for targets, present, kind in ((prop.production_functions, production, "production function"),
                                       (prop.proof_entries, proofs, "proof entry")):
            for name in targets:
                required += 1
                if name not in functions:
                    ev.add("missing", f"{prop.name}: {kind} missing: {name}")
                    missing += 1
                    continue
                present.append(name)
                if notes := functions[name]["failed_proof_notes"]:
                    failed[name] = notes
        for name in prop.production_functions:
            required += 1
            if name in functions:
                obligations[name] = functions[name]["obligation_proof_notes"]
            if prop.proof_note not in obligations.get(name, ()):
                ev.add("missing", f"{prop.name}: proof obligation note {prop.proof_note!r} missing from {name}")
                missing += 1
        bound = before == missing
        if any(prop.proof_note in notes or name in proofs for name, notes in failed.items()):
            status = diagnostic or "unproved"
        elif not functions or diagnostic == "incomplete":
            status = "incomplete"
        elif not bound:
            status = "missing"
        else:
            status = "verified" if report_valid else "incomplete"
        properties.append({
            "name": prop.name, "status": status, "present": bound,
            "production": production, "proof_entries": proofs,
            "obligations": obligations, "failed_proof_notes": failed,
        })
    ev.details.update(properties=properties, required_entries=required, missing_entries=missing)
    return ev


def configure_z3(run: Run) -> None:
    """Measure the selected solver and pin that same executable for Verus."""
    override = run.env.get("VERUS_Z3_PATH")
    if override is not None:
        if not override.strip():
            raise CheckError("invalid", "VERUS_Z3_PATH is empty")
        if "/" in override:
            solver = run.root / override
        else:
            candidate = shutil.which(override, path=run.env.get("PATH"))
            if not candidate:
                raise CheckError("tool-missing", f"cannot find Z3 from VERUS_Z3_PATH={override!r}")
            solver = Path(candidate)
    else:
        # In the pinned release cargo-verus launches its sibling verus, which
        # resolves symlinks and uses its own adjacent z3, not the first on PATH.
        plugin = shutil.which("cargo-verus", path=run.env.get("PATH"))
        if not plugin:
            raise CheckError("tool-missing", f"cannot find cargo-verus for Verus {VERUS_VERSION}")
        driver = Path(plugin).resolve().with_name("verus").resolve()
        solver = driver.with_name("z3")
    executable = str(solver.resolve())
    run.details["z3_path"] = executable
    try:
        proc = subprocess.run([executable, "--version"], cwd=run.root, env=run.env,
                              text=True, capture_output=True, timeout=10)
    except OSError as exc:
        raise CheckError("tool-missing", f"cannot run Z3 at {executable}: {exc}") from exc
    match = re.fullmatch(r"Z3 version (\d+\.\d+\.\d+)(?: - 64 bit)?", proc.stdout.strip())
    if proc.returncode or not match:
        raise CheckError("invalid", f"cannot determine Z3 version at {executable}: {proc.stdout!r} {proc.stderr!r}")
    run.details["z3"] = match[1]
    if match[1] != Z3_VERSION:
        raise CheckError("invalid", f"Z3 version mismatch at {executable}: {match[1]}, expected {Z3_VERSION}")
    run.env["VERUS_Z3_PATH"] = executable


def parse_root_report(stdout: str) -> dict:
    # --fwd-verus-args-to roots leaves dependency summaries in text mode.
    # Consume only successful summaries, then require one complete JSON value.
    pos = 0
    summary = re.compile(r"\s*verification results:: \d+ verified, 0 errors\s*\n")
    while match := summary.match(stdout, pos):
        pos = match.end()
    return json.loads(stdout[pos:], object_pairs_hook=unique_fields)


def verify(run: Run) -> list[tuple[str, str]]:
    trust, exclusions = scan_verus_boundaries(run.root / run.req.source_root)
    configure_z3(run)
    proc = run.execute([
        "cargo", "verus", "verify", "-p", run.req.package, "--features", "verus",
        "--locked", "--fwd-verus-args-to", "roots", "--", "--no-cheating", "--output-json",
    ])
    if any(marker in proc.stderr.lower() for marker in (
        "no such command: `verus`", "no such command: verus", "no such subcommand: verus",
        "verus: required rust toolchain", "verus: command not found", "could not find `verus`",
    )):
        raise CheckError("tool-missing", f"tool missing: cargo verus / verus {VERUS_VERSION}")
    try:
        documents = [parse_root_report(proc.stdout)]
    except ValueError as exc:
        ev = evaluate_verus_documents([], run.req, trust, proc.stderr + "\n" + proc.stdout, exclusions)
        ev.add("incomplete", f"cannot parse Verus root JSON: {exc}")
    else:
        ev = evaluate_verus_documents(documents, run.req, trust, proc.stderr, exclusions)
    if proc.returncode and not any(cat in {"counterexample", "incomplete", "unproved"} for cat, _ in ev.findings):
        ev.add("unproved" if proc.returncode == 101 else "incomplete", f"cargo verus exited with status {proc.returncode}")
    run.details.update(ev.details)
    return ev.findings


def main(argv: list[str] | None = None) -> int:
    return run_check("verus", verify, argv)


if __name__ == "__main__":
    raise SystemExit(main())
