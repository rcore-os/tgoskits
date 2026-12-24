#!/usr/bin/env python3
"""Deterministic tests for the pinned Kani and Verus evidence checkers."""

import copy
import datetime as dt
import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

FIXTURES = Path(__file__).with_name("fixtures")


def _load(name: str):
    path = Path(__file__).with_name(f"{name}.py")
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


check_kani = _load("check_kani")
check_verus = _load("check_verus")
KANI_PACKAGES = check_kani.KANI_PACKAGES
VERUS_PACKAGES = check_verus.VERUS_PACKAGES


def make_kani_sources(root: Path, requirement, unwind_overrides=None) -> dict:
    unwind_overrides = unwind_overrides or {}
    relative_file = requirement.source_prefix + "verification.rs"
    path = root / relative_file
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = ["// generated harness source"]
    locations = {}
    for harness in requirement.harnesses:
        lines.extend([""] * 6)
        expected_unwind = unwind_overrides.get(harness.name, harness.unwind)
        if expected_unwind is not None:
            lines.append(f"#[kani::unwind({expected_unwind})]")
        lines.append("#[kani::proof]")
        fn_line = len(lines) + 1
        lines.append(f"fn {harness.name}() {{}}")
        locations[harness.name] = {
            "file": relative_file,
            "start_line": fn_line,
            "end_line": fn_line,
        }
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return locations


def _install_fixture_sources(root: Path, requirement, report: dict) -> None:
    by_name = {item.name: item for item in requirement.harnesses}
    by_file: dict[str, list[tuple[int, dict]]] = {}
    for meta in report["harness_metadata"]:
        harness = by_name.get(meta["pretty_name"].rsplit("::", 1)[-1])
        if harness is not None:
            by_file.setdefault(meta["source"]["file"], []).append(
                (meta["source"]["start_line"], harness)
            )
    for relative, entries in by_file.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        lines = [""] * max(line + 1 for line, _ in entries)
        for start_line, harness in entries:
            if harness.unwind is not None:
                lines[start_line - 3] = f"#[kani::unwind({harness.unwind})]"
            lines[start_line - 2] = "#[kani::proof]"
            lines[start_line - 1] = f"fn {harness.name}() {{}}"
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def sync_property_details(report: dict) -> None:
    for result in report["verification_results"]["results"]:
        checks = result.get("checks", [])
        if checks:
            expected, _ = check_kani._expected_property_counts(checks)
        else:
            expected = {
                field: None
                for field in ("total_properties", *check_kani.PROPERTY_COUNT_FIELDS)
            }
        for entry in report["property_details"]:
            if entry["harness_id"] == result["harness_id"]:
                entry["property_details"] = expected
                break


def kani_report(requirement, locations: dict) -> dict:
    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    harness_meta = []
    cbmc_entries = []
    results = []
    property_details = []
    for harness in requirement.harnesses:
        name = f"verification::{harness.name}"
        harness_meta.append(
            {
                "pretty_name": name,
                "crate_name": requirement.crate_name,
                "source": locations[harness.name],
                "attributes": {"kind": "Proof", "should_panic": False},
                "is_automatically_generated": False,
                "is_bounded": False,
            }
        )
        cbmc_entries.append(
            {
                "harness_id": name,
                "cbmc_metadata": {"version": "6.11.0"},
                "configuration": {"object_bits": 16, "solver": requirement.solver},
            }
        )
        checks = [
            {
                "id": 1,
                "function": name,
                "status": "Success",
                "description": "attempt to calculate the remainder with a divisor of zero",
                "category": "assertion",
            }
        ]
        for index, cover_name in enumerate(harness.covers):
            checks.append(
                {
                    "id": index + 2,
                    "function": name,
                    "status": "Satisfied",
                    "description": cover_name,
                    "category": "cover",
                }
            )
        results.append({"harness_id": name, "status": "Success", "checks": checks})
        property_details.append(
            {
                "harness_id": name,
                "property_details": {
                    "total_properties": len(checks),
                    "passed": 1,
                    "failed": 0,
                    "unreachable": 0,
                    "undetermined": 0,
                    "solver_error": 0,
                    "satisfied": len(harness.covers),
                    "unsatisfiable": 0,
                    "covered": 0,
                    "uncovered": 0,
                },
            }
        )
    return {
        "metadata": {
            "version": "1.0",
            "timestamp": now,
            "kani_version": "0.68.0",
            "target": "x86_64-unknown-linux-gnu",
            "build_mode": "release",
        },
        "tools": {
            "kani": "0.68.0",
            "rustc": "rustc 1.100.0-nightly (8925ea358 2026-08-20)",
            "cbmc": "6.11.0 (cbmc-6.11.0)",
        },
        "project": {"crate_name": [requirement.crate_name]},
        "harness_metadata": harness_meta,
        "cbmc": cbmc_entries,
        "coverage": {"enabled": False},
        "error_details": [
            {"harness_id": item["pretty_name"], "has_errors": False}
            for item in harness_meta
        ],
        "property_details": property_details,
        "verification_results": {
            "summary": {
                "total_harnesses": len(results),
                "executed": len(results),
                "status": "completed",
                "successful": len(results),
                "failed": 0,
            },
            "results": results,
        },
    }


class KaniEvidenceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp_dir.cleanup)
        self.root = Path(self.temp_dir.name)

    def evaluate(self, report, requirement, root=None):
        return check_kani.evaluate_report(
            report, requirement, dt.datetime.now(dt.timezone.utc), root or self.root
        )

    def _result(self, report, harness_name):
        for result in report["verification_results"]["results"]:
            if result["harness_id"].rsplit("::", 1)[-1] == harness_name:
                return result
        raise AssertionError(harness_name)

    def _fixture(self):
        report = json.loads((FIXTURES / "kani-ax-memory-addr.json").read_text())
        report["metadata"]["timestamp"] = dt.datetime.now(dt.timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        )
        requirement = KANI_PACKAGES["ax-memory-addr"]
        _install_fixture_sources(self.root, requirement, report)
        return report, requirement

    def test_real_fixed_version_report_passes(self):
        report, requirement = self._fixture()
        evaluation = self.evaluate(report, requirement)
        self.assertTrue(evaluation.ok, evaluation.findings)
        self.assertEqual(evaluation.summary["schema"], "kani-1.0")
        self.assertEqual(evaluation.summary["solvers"], ["cadical"])
        self.assertTrue(any("empty_range_inside_nonempty_range" in spec["covers"] for spec in evaluation.summary["harness_specs"]))

    def test_all_packages_pass_with_declared_requirements(self):
        for package, requirement in KANI_PACKAGES.items():
            with self.subTest(package=package):
                locations = make_kani_sources(self.root, requirement)
                evaluation = self.evaluate(kani_report(requirement, locations), requirement)
                self.assertTrue(evaluation.ok, evaluation.findings)

    def test_selected_not_executed_and_missing_harness_are_distinguished(self):
        report, requirement = self._fixture()
        removed = report["verification_results"]["results"].pop()
        report["property_details"] = [
            entry for entry in report["property_details"]
            if entry["harness_id"] != removed["harness_id"]
        ]
        report["verification_results"]["summary"]["executed"] -= 1
        report["verification_results"]["summary"]["successful"] -= 1
        evaluation = self.evaluate(report, requirement)
        self.assertIn("incomplete", {category for category, _ in evaluation.findings})
        self.assertTrue(any("selected harness was not executed" in msg for _, msg in evaluation.findings))

        report, requirement = self._fixture()
        removed = report["harness_metadata"][0]["pretty_name"]
        report["harness_metadata"] = [
            item for item in report["harness_metadata"] if item["pretty_name"] != removed
        ]
        report["verification_results"]["results"] = [
            item for item in report["verification_results"]["results"]
            if item["harness_id"] != removed
        ]
        report["cbmc"] = [item for item in report["cbmc"] if item["harness_id"] != removed]
        report["error_details"] = [
            item for item in report["error_details"] if item["harness_id"] != removed
        ]
        report["property_details"] = [
            item for item in report["property_details"] if item["harness_id"] != removed
        ]
        report["verification_results"]["summary"]["total_harnesses"] -= 1
        report["verification_results"]["summary"]["executed"] -= 1
        report["verification_results"]["summary"]["successful"] -= 1
        evaluation = self.evaluate(report, requirement)
        self.assertTrue(any("required harness missing" in msg for _, msg in evaluation.findings))
        self.assertNotIn(removed, str(evaluation.findings))

    def test_stale_schema_and_solver_mismatch_are_invalid(self):
        report, requirement = self._fixture()
        report["metadata"]["timestamp"] = "2020-01-01T00:00:00Z"
        self.assertIn("stale", {c for c, _ in self.evaluate(report, requirement).findings})

        report, requirement = self._fixture()
        report["cbmc"][0]["configuration"]["solver"] = "kissat"
        self.assertIn("invalid", {c for c, _ in self.evaluate(report, requirement).findings})

        report, requirement = self._fixture()
        report["schema_version"] = "0.1.0"
        self.assertIn("invalid", {c for c, _ in self.evaluate(report, requirement).findings})

    def test_property_details_and_summary_counts_reconcile(self):
        report, requirement = self._fixture()
        report["property_details"][0]["property_details"]["total_properties"] += 1
        evaluation = self.evaluate(report, requirement)
        self.assertIn("invalid", {c for c, _ in evaluation.findings})
        self.assertTrue(any("property_details mismatch" in msg for _, msg in evaluation.findings))

        report, requirement = self._fixture()
        report["verification_results"]["summary"]["successful"] = 10
        evaluation = self.evaluate(report, requirement)
        self.assertIn("invalid", {c for c, _ in evaluation.findings})
        self.assertTrue(any("success/failure counts" in msg for _, msg in evaluation.findings))

    def test_unwind_and_named_covers_are_checked(self):
        requirement = KANI_PACKAGES["rsext4"]
        target = requirement.harnesses[0]
        locations = make_kani_sources(
            self.root, requirement, {target.name: (target.unwind or 0) - 1}
        )
        report = kani_report(requirement, locations)
        self.assertIn("incomplete", {c for c, _ in self.evaluate(report, requirement).findings})

        report, requirement = self._fixture()
        target = next(h for h in requirement.harnesses if h.covers)
        result = self._result(report, target.name)
        result["checks"] = [c for c in result["checks"] if c["category"] != "cover"]
        sync_property_details(report)
        evaluation = self.evaluate(report, requirement)
        cover_name = target.covers[0]
        self.assertTrue(any(cover_name in msg for _, msg in evaluation.findings))

        report, requirement = self._fixture()
        result = self._result(report, target.name)
        cover = next(c for c in result["checks"] if c["category"] == "cover")
        original_name = cover["description"]
        cover["description"] = "replacement_condition"
        sync_property_details(report)
        evaluation = self.evaluate(report, requirement)
        self.assertTrue(any(f"required cover missing: {original_name}" in msg for _, msg in evaluation.findings))

        report, requirement = self._fixture()
        result = self._result(report, target.name)
        cover = next(c for c in result["checks"] if c["category"] == "cover")
        cover_name = cover["description"]
        cover["status"] = "Unsatisfiable"
        sync_property_details(report)
        evaluation = self.evaluate(report, requirement)
        self.assertIn("incomplete", {c for c, _ in evaluation.findings})
        self.assertTrue(any(cover_name in msg for _, msg in evaluation.findings))

    def test_failure_classification_uses_real_error_fields(self):
        requirement = KANI_PACKAGES["ax-memory-addr"]
        locations = make_kani_sources(self.root, requirement)

        for description in (
            "this construct is not currently supported by Kani",
            "Function `missing` with missing definition is unreachable",
        ):
            with self.subTest(description=description):
                report = kani_report(requirement, locations)
                first = report["verification_results"]["results"][0]
                first["status"] = "Failure"
                first["checks"].append(
                    {
                        "id": 99,
                        "function": first["harness_id"],
                        "status": "Failure",
                        "description": description,
                        "category": "assertion",
                    }
                )
                sync_property_details(report)
                report["verification_results"]["summary"]["successful"] -= 1
                report["verification_results"]["summary"]["failed"] = 1
                report["error_details"][0] = {
                    "harness_id": first["harness_id"],
                    "has_errors": True,
                    "error_type": "verification_failure",
                    "failed_properties_type": "Other",
                    "exit_status": "properties_failed",
                }
                evaluation = self.evaluate(report, requirement)
                categories = {c for c, _ in evaluation.findings}
                self.assertIn("incomplete", categories)
                self.assertNotIn("counterexample", categories)

        report = kani_report(requirement, locations)
        first = report["verification_results"]["results"][0]
        first["status"] = "Failure"
        first["checks"].append(
            {
                "id": 99,
                "function": first["harness_id"],
                "status": "Failure",
                "description": "assertion failed: boom",
                "category": "assertion",
            }
        )
        sync_property_details(report)
        report["verification_results"]["summary"]["successful"] -= 1
        report["verification_results"]["summary"]["failed"] = 1
        report["error_details"][0] = {
            "harness_id": first["harness_id"],
            "has_errors": True,
            "error_type": "assertion_failure",
            "failed_properties_type": "PanicsOnly",
            "exit_status": "properties_failed",
        }
        evaluation = self.evaluate(report, requirement)
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("counterexample", categories)
        self.assertNotIn("incomplete", categories)

        for exit_status, error_type, expected_text in (
            ("timeout", "property_error", "timed out"),
            ("out_of_memory", "property_error", "out of memory"),
            ("exit_code_7", "property_error", "status 7"),
        ):
            with self.subTest(exit_status=exit_status):
                report = kani_report(requirement, locations)
                first = report["verification_results"]["results"][0]
                first["status"] = "Failure"
                first["checks"] = []
                sync_property_details(report)
                for entry in report["property_details"]:
                    if entry["harness_id"] == first["harness_id"]:
                        entry["property_details"]["error"] = "Could not extract property details"
                        break
                report["verification_results"]["summary"]["successful"] -= 1
                report["verification_results"]["summary"]["failed"] = 1
                report["error_details"][0] = {
                    "harness_id": first["harness_id"],
                    "has_errors": True,
                    "error_type": error_type,
                    "failed_properties_type": "Error",
                    "exit_status": exit_status,
                }
                evaluation = self.evaluate(report, requirement)
                categories = {c for c, _ in evaluation.findings}
                self.assertIn("incomplete", categories)
                self.assertNotIn("invalid", categories)
                self.assertNotIn("counterexample", categories)
                self.assertTrue(any(expected_text in msg for _, msg in evaluation.findings))

        report = kani_report(requirement, locations)
        first = report["verification_results"]["results"][0]
        first["status"] = "Undetermined"
        report["verification_results"]["summary"]["successful"] -= 1
        self.assertIn("unproved", {c for c, _ in self.evaluate(report, requirement).findings})


class VerusEvidenceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.requirement = VERUS_PACKAGES["ax-memory-set"]
        self.fixture = json.loads((FIXTURES / "verus-ax-memory-set.json").read_text())

    def evaluate(self, document, trust_items=None, diagnostics="", exclusions=None):
        return check_verus.evaluate_verus_documents(
            [document], self.requirement, trust_items or [], diagnostics, exclusions
        )

    def test_real_fixed_version_report_passes(self):
        document = copy.deepcopy(self.fixture)
        evaluation = self.evaluate(document)
        self.assertEqual(evaluation.findings, [])
        self.assertEqual(
            [prop["name"] for prop in evaluation.details["properties"]],
            [prop.name for prop in self.requirement.properties],
        )

    def test_proof_obligation_notes_are_required(self):
        document = copy.deepcopy(self.fixture)
        key = next(k for k in document["func-details"] if k.endswith("GapSearch::new"))
        document["func-details"][key]["obligation_proof_notes"] = []
        evaluation = self.evaluate(document)
        self.assertIn("missing", {c for c, _ in evaluation.findings})
        self.assertTrue(any("gap_search_request_validation" in msg for _, msg in evaluation.findings))

    def test_failed_proof_note_is_unproved_not_a_diagnostic(self):
        document = copy.deepcopy(self.fixture)
        key = next(k for k in document["func-details"] if k.endswith("GapSearch::in_gap"))
        document["func-details"][key]["failed_proof_notes"] = [
            "gap_search_none_implies_no_candidate"
        ]
        document["verification-results"]["success"] = False
        document["verification-results"]["errors"] = 1
        evaluation = self.evaluate(document)
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("unproved", categories)
        self.assertNotIn("counterexample", categories)
        self.assertNotIn("incomplete", categories)
        self.assertTrue(any("failed proof obligation note" in msg for _, msg in evaluation.findings))

    def test_diagnostics_classify_timeout_and_counterexample(self):
        document = copy.deepcopy(self.fixture)
        document["verification-results"]["success"] = False
        document["verification-results"]["errors"] = 1
        evaluation = self.evaluate(document, diagnostics="error: resource limit (rlimit) exceeded")
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("incomplete", categories)
        self.assertNotIn("counterexample", categories)

        evaluation = self.evaluate(document, diagnostics="error: failed this postcondition")
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("counterexample", categories)
        self.assertNotIn("incomplete", categories)

        evaluation = self.evaluate(document, diagnostics="error: could not compile")
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("unproved", categories)
        self.assertNotIn("counterexample", categories)

    def test_errors_without_counterexample_are_unproved(self):
        document = copy.deepcopy(self.fixture)
        document["verification-results"]["success"] = False
        document["verification-results"]["errors"] = 2
        evaluation = self.evaluate(document)
        self.assertIn("unproved", {c for c, _ in evaluation.findings})
        self.assertNotIn("counterexample", {c for c, _ in evaluation.findings})

    def test_failed_note_uses_actual_diagnostic_category(self):
        document = copy.deepcopy(self.fixture)
        key = next(k for k in document["func-details"] if k.endswith("GapSearch::in_gap"))
        document["func-details"][key]["failed_proof_notes"] = [
            "gap_search_none_implies_no_candidate"
        ]
        document["verification-results"]["success"] = False
        document["verification-results"]["errors"] = 1

        evaluation = self.evaluate(document, diagnostics="error: postcondition not satisfied")
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("counterexample", categories)
        self.assertNotIn("unproved", categories)
        self.assertNotIn("incomplete", categories)

        evaluation = self.evaluate(document, diagnostics="error: resource limit (rlimit) exceeded")
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("incomplete", categories)
        self.assertNotIn("counterexample", categories)

        evaluation = self.evaluate(document, diagnostics="error: could not compile")
        categories = {c for c, _ in evaluation.findings}
        self.assertIn("unproved", categories)
        self.assertNotIn("counterexample", categories)

    def test_boundary_scanner_separates_trust_and_explicit_exclusions(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            (root / "src").mkdir()
            (root / "src/lib.rs").write_text(
                """\
const TEXT: &str = "verifier::trusted // verifier::external";
// verifier::trusted
/* /* nested */ verifier::external_body */
#[verifier::external]
fn excluded() {}
#[verus_verify(external)]
fn excluded_by_macro() {}
#[verifier::external_body]
fn trusted() {}
#[verus_verify(external_type_specification)]
fn trusted_specification() {}
""",
                encoding="utf-8",
            )
            trust, exclusions = check_verus.scan_verus_boundaries(root)
            self.assertEqual(len(trust), 2)
            self.assertTrue(any("verifier::external_body" in item for item in trust))
            self.assertTrue(
                any("verus_verify(external_type_specification)" in item for item in trust)
            )
            self.assertEqual(len(exclusions), 2)
            self.assertTrue(any("verifier::external" in item for item in exclusions))
            self.assertTrue(any("verus_verify(external)" in item for item in exclusions))

        trust, exclusions = check_verus.scan_verus_boundaries(
            check_verus.WORKSPACE_ROOT / "memory/memory_set"
        )
        self.assertEqual(trust, [])
        self.assertTrue(any("verifier::external" in item for item in exclusions))

    def test_explicit_exclusions_are_recorded_without_becoming_trust(self):
        document = copy.deepcopy(self.fixture)
        evaluation = self.evaluate(
            document, exclusions=["src/gaps/search.rs:68: verifier::external"]
        )
        self.assertEqual(evaluation.findings, [])
        self.assertEqual(evaluation.details["exclusions"], 1)
        self.assertEqual(
            evaluation.details["exclusion_sites"],
            ["src/gaps/search.rs:68: verifier::external"],
        )

    def test_required_metadata_fields_are_enforced(self):
        for section, field in (
            ("verus", "commit"),
            ("verus", "profile"),
            ("verification-results", "encountered-error"),
        ):
            with self.subTest(field=field):
                document = copy.deepcopy(self.fixture)
                del document[section][field]
                self.assertIn("invalid", {c for c, _ in self.evaluate(document).findings})

    def test_trust_focus_and_tool_metadata_are_checked(self):
        document = copy.deepcopy(self.fixture)
        self.assertIn(
            "trust",
            {c for c, _ in self.evaluate(document, trust_items=["src/x.rs:1: verus::trusted"]).findings},
        )

        document = copy.deepcopy(self.fixture)
        document["verification-results"]["is-verifying-entire-crate"] = False
        self.assertIn("incomplete", {c for c, _ in self.evaluate(document).findings})

        document = copy.deepcopy(self.fixture)
        document["verus"]["version"] = "0.0.0"
        self.assertIn("invalid", {c for c, _ in self.evaluate(document).findings})


if __name__ == "__main__":
    unittest.main()
