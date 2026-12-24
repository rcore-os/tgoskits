#!/usr/bin/env python3
"""Deterministic tests for the pinned Kani and Verus evidence checkers."""

import contextlib
import copy
import datetime as dt
import io
import json
import subprocess
import sys
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))

import _verification as runner
import _verification_manifest as manifests
import check_kani
import check_verus
from _verification_manifest import CheckError, load_requirements

FIXTURES = Path(__file__).with_name("fixtures")


def sync_property_details(report: dict) -> None:
    for result in report["verification_results"]["results"]:
        checks = result.get("checks", [])
        fields = ("total_properties", *check_kani.PROPERTY_COUNT_FIELDS)
        counts = dict.fromkeys(fields, 0 if checks else None)
        for check in checks:
            status = check["status"].lower()
            counts[{"success": "passed", "failure": "failed"}.get(status, status)] += 1
            counts["total_properties"] += 1
        for entry in report["property_details"]:
            if entry["harness_id"] == result["harness_id"]:
                entry["property_details"] = counts
                break


class KaniEvidenceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp_dir.cleanup)
        self.root = Path(self.temp_dir.name)

    def evaluate(self, report, requirement, root=None):
        started = dt.datetime.fromisoformat("2026-12-21T13:55:13+00:00")
        return check_kani.evaluate_report(
            report, requirement, started, root or self.root, finished=started + dt.timedelta(seconds=1)
        )

    def _result(self, report, harness_name):
        for result in report["verification_results"]["results"]:
            if result["harness_id"] == harness_name:
                return result
        raise AssertionError(harness_name)

    def _fixture(self):
        report = json.loads((FIXTURES / "kani-ax-memory-addr.json").read_text())
        # Reconstruct the locations recorded by this fixed-version sample, not
        # today's line numbers or the list of obligations maintained by the checker.
        lines = []
        for meta in report["harness_metadata"]:
            source = meta["source"]
            line = source["start_line"]
            lines.extend([""] * (line - len(lines)))
            lines[line - 2] = "#[kani::proof]"
            lines[line - 1] = f"fn {meta['pretty_name'].rsplit('::', 1)[-1]}() {{}}"
        path = self.root / source["file"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        return report, load_requirements(runner.WORKSPACE_ROOT, "ax-memory-addr", "kani")

    def test_real_fixed_version_report_passes(self):
        report, requirement = self._fixture()
        evaluation = self.evaluate(report, requirement)
        self.assertTrue(evaluation.ok, evaluation.findings)
        self.assertEqual(evaluation.summary["schema"], "kani-1.0")
        self.assertEqual(evaluation.summary["solvers"], ["cadical"])
        self.assertTrue(any("empty_range_inside_nonempty_range" in spec["covers"] for spec in evaluation.summary["harness_specs"]))

    def test_successful_safety_checks_do_not_replace_harness_assertions(self):
        report, req = self._fixture()
        result = self._result(report, "verification::page_iter_rejects_invalid_page_sizes")
        check = result["checks"][0]
        for category, description in (
            ("unreachable", "unreachable code"),
            ("pointer_dereference", "dereference failure: pointer NULL"),
            ("assertion", "attempt to subtract with overflow"),
        ):
            with self.subTest(category=category):
                check.update(category=category, description=description)
                evaluation = self.evaluate(report, req)
                self.assertIn("incomplete", {c for c, _ in evaluation.findings})
                self.assertIn(result["harness_id"], str(evaluation.findings))

    def test_wrong_module_cannot_satisfy_a_required_harness(self):
        report, requirement = self._fixture()
        original = report["harness_metadata"][0]["pretty_name"]
        renamed = json.loads(json.dumps(report).replace(original, "other::" + original))
        evaluation = self.evaluate(renamed, requirement)
        self.assertTrue(any(c == "missing" and original in msg for c, msg in evaluation.findings))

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
        self.assertIn(removed, str(evaluation.findings))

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
        report["verification_results"]["summary"]["successful"] -= 1
        evaluation = self.evaluate(report, requirement)
        self.assertIn("invalid", {c for c, _ in evaluation.findings})
        self.assertTrue(any("success/failure counts" in msg for _, msg in evaluation.findings))

    def test_unwind_must_come_from_the_bound_source(self):
        report, req = self._fixture()
        target = report["harness_metadata"][0]
        harness = next(h for h in req.harnesses if h.name == target["pretty_name"])
        req = replace(req, harnesses=(replace(harness, unwind=3),))
        path = self.root / target["source"]["file"]
        lines = path.read_text().splitlines()
        for annotation, expected in (("#[kani::unwind(2)]", False), ("// #[kani::unwind(3)]", False),
                                     ("#[kani::unwind(3)]", True)):
            lines[target["source"]["start_line"] - 3] = annotation
            path.write_text("\n".join(lines) + "\n")
            result = self.evaluate(report, req)
            self.assertEqual(result.ok, expected, result.findings)
            if not expected:
                self.assertIn("incomplete", {c for c, _ in result.findings})

    def test_pinned_tool_versions_are_exact(self):
        for field, value in (("cbmc", "6.11.01"), ("kani", "0.68.1"), ("rustc", "rustc 1.100.1")):
            with self.subTest(field=field):
                report, req = self._fixture()
                report["tools"][field] = value
                self.assertIn("invalid", {c for c, _ in self.evaluate(report, req).findings})

    def test_named_covers_are_checked_per_harness(self):
        report, requirement = self._fixture()
        target = next(h for h in requirement.harnesses if "empty_aligned_range" in h.covers)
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
        baseline, requirement = self._fixture()
        first_id = baseline["verification_results"]["results"][0]["harness_id"]
        index = next(i for i, row in enumerate(baseline["error_details"]) if row["harness_id"] == first_id)

        for description in (
            "this construct is not currently supported by Kani",
            "Function `missing` with missing definition is unreachable",
            "unwinding assertion loop 0",
        ):
            with self.subTest(description=description):
                report = copy.deepcopy(baseline)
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
                report["error_details"][index] = {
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

        report = copy.deepcopy(baseline)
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
        report["error_details"][index] = {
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
                report = copy.deepcopy(baseline)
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
                report["error_details"][index] = {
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

        report = copy.deepcopy(baseline)
        first = report["verification_results"]["results"][0]
        first["status"] = "Undetermined"
        report["verification_results"]["summary"]["successful"] -= 1
        self.assertIn("unproved", {c for c, _ in self.evaluate(report, requirement).findings})


class VerusEvidenceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.requirement = load_requirements(runner.WORKSPACE_ROOT, "ax-memory-set", "verus")
        self.fixture = json.loads((FIXTURES / "verus-ax-memory-set.json").read_text())

    def evaluate(self, document, trust_items=None, diagnostics="", exclusions=None):
        return check_verus.evaluate_verus_documents(
            [document], self.requirement, trust_items or [], diagnostics, exclusions
        )

    def test_real_fixed_version_report_passes(self):
        document = copy.deepcopy(self.fixture)
        evaluation = self.evaluate(document)
        self.assertEqual(evaluation.findings, [])
        self.assertTrue(all(p["status"] == "verified" for p in evaluation.details["properties"]))

    def test_dependency_output_cannot_replace_root_proof(self):
        prefix = "verification results:: 2123 verified, 0 errors\n"
        doc = copy.deepcopy(self.fixture)
        details = doc["func-details"]
        local = next(key for key in details if key.endswith("GapSearch::new"))
        details["core::num::checked_add"] = {"obligation_proof_notes": [], "failed_proof_notes": []}
        text = json.dumps(doc)
        self.assertEqual(self.evaluate(check_verus.parse_root_report(prefix + text)).findings, [])
        for invalid in (prefix, text + text, prefix.replace("0 errors", "1 errors") + text, '{"a":0,"a":1}'):
            with self.assertRaises(ValueError):
                check_verus.parse_root_report(invalid)
        details["dependency::" + local] = details.pop(local)
        self.assertIn("missing", {c for c, _ in self.evaluate(doc).findings})

    def test_two_partial_reports_do_not_make_one_complete_proof(self):
        left, right = copy.deepcopy(self.fixture), copy.deepcopy(self.fixture)
        for key in list(left["func-details"]):
            del (left if key.endswith("GapSearch::new") else right)["func-details"][key]
        ev = check_verus.evaluate_verus_documents([left, right], self.requirement, [])
        self.assertIn("incomplete", {c for c, _ in ev.findings})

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

    def test_mixed_assumptions_are_scoped_to_kani_proofs(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            (root / "src").mkdir()
            library = root / "src/lib.rs"
            gated = "#![cfg_attr(not(test), no_std)]\n#[cfg(kani)]\nmod checks;\n"
            library.write_text(gated)
            proof = root / "src/checks.rs"
            proof.write_text('''#[kani::proof]
fn bounded() {
    // admit(); assume(false);
    let _ = r#"assume(false);"#;
    kani::assume(true);
}
''')
            self.assertEqual(check_verus.scan_verus_boundaries(root), ([], []))
            proof.write_text('''#[kani::proof]
fn bounded() {
    if cond { kani::assume(ok); }
    for i in values { match i { 0 => { kani::assume(valid); }, _ => {} } }
    let constrain = |x| { kani::assume(x); };
}
''')
            self.assertEqual(check_verus.scan_verus_boundaries(root), ([], []))
            proof.write_text('''#[kani::proof]
fn bounded() {
    if cond { kani::assume(ok); assume(false); }
    fn other() { kani::assume(false); }
}
''')
            trust, _ = check_verus.scan_verus_boundaries(root)
            self.assertEqual(len(trust), 2)
            self.assertTrue(any(item.endswith(": assume") for item in trust))
            self.assertTrue(any(item.endswith(": kani::assume") for item in trust))
            proof.write_text("#[kani::proof]\nfn bounded() { if cond { kani::assume(ok); } }\n")
            library.write_text("mod checks;\n")
            trust, _ = check_verus.scan_verus_boundaries(root)
            self.assertTrue(any("kani::assume" in site for site in trust))
            library.write_text(gated)
            for call in ("assume(false)", "admit()", "unknown::assume(false)",
                         "other::kani::assume(false)", "assume\n(false)", "kani::assume(true); assume(false)"):
                with self.subTest(call=call):
                    proof.write_text(f"#[kani::proof]\nfn bounded() {{ kani::assume(true); {call}; }}")
                    trust, _ = check_verus.scan_verus_boundaries(root)
                    self.assertTrue(trust, call)
            proof.write_bytes(b"\xff")
            with self.assertRaises(CheckError):
                check_verus.scan_verus_boundaries(root)

    def test_nested_functions_do_not_inherit_the_outer_kani_proof(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            (root / "src").mkdir()
            (root / "src/lib.rs").write_text('''#[cfg(kani)]
#[kani::proof]
fn bounded() {
    fn array(x: [u8; 4]) -> [u8; 4] { kani::assume(x[0] > 0); x }
    fn generic() -> Foo<{ 1 }, { 2 }> { kani::assume(false); Foo }
    fn expanded() -> ty!{} { kani::assume(false); 0 }
    match x {
        0 => { fn helper() {} },
        1 => { kani::assume(ok); },
        _ => {}
    }
    if cond { kani::assume(ok); }
}
''')
            trust, _ = check_verus.scan_verus_boundaries(root)
            self.assertEqual(trust, [f"src/lib.rs:{line}: kani::assume" for line in (4, 5, 6)])

    def test_unresolved_source_is_not_a_clean_trust_scan(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "src").mkdir()
            (root / "extra.rs").write_text("#[verifier::external_body]\nfn extra() {}")
            for statement in ('#[path = "../extra.rs"] mod extra;', 'include!("../extra.rs");'):
                (root / "src/lib.rs").write_text(statement)
                with self.subTest(statement=statement), self.assertRaisesRegex(CheckError, "cannot resolve"):
                    check_verus.scan_verus_boundaries(root)

    def test_existing_filesystem_proofs_do_not_require_verus_trust(self):
        trust, _ = check_verus.scan_verus_boundaries(runner.WORKSPACE_ROOT / "fs/rsext4")
        self.assertEqual(trust, [])

    def test_production_binding_rejects_a_same_named_function_in_another_module(self):
        doc = copy.deepcopy(self.fixture)
        original = next(k for k in doc["func-details"] if k.endswith("GapSearch::in_gap"))
        doc["func-details"][original.replace("::search::", "::different::")] = doc["func-details"].pop(original)
        evaluation = self.evaluate(doc)
        self.assertIn("missing", {c for c, _ in evaluation.findings})

    def test_only_a_resolved_function_can_be_excluded(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            (root / "src").mkdir()
            source = root / "src/search.rs"
            self.requirement = replace(self.requirement, exclusions=("ax_memory_set::search::Index::skip",))

            def evaluate(item):
                source.write_text(item)
                trust, exclusions = check_verus.scan_verus_boundaries(root)
                self.assertEqual(len(exclusions), 1)
                return self.evaluate(self.fixture, trust_items=trust, exclusions=exclusions)

            allowed = '''impl Index {
                #[cfg_attr(all(feature = "verus", verus_only), verifier::external)]
                pub(crate) const fn skip() {}
            }'''
            accepted = evaluate(allowed)
            self.assertEqual(accepted.findings, [])
            self.assertTrue(accepted.details["exclusion_sites"][0].endswith(" -> search::Index::skip"))
            denied = evaluate(allowed.replace("impl Index", "impl Other"))
            self.assertIn("trust", {c for c, _ in denied.findings})
            # Even a malformed in-memory declaration cannot authorize a whole type.
            self.requirement = replace(self.requirement, exclusions=("ax_memory_set::<unknown>",))
            unresolved = evaluate("#[verifier::external]\nstruct Index;")
            self.assertIn("trust", {c for c, _ in unresolved.findings})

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


class PackageEvidenceTests(unittest.TestCase):
    DECLARATION = '''from _verification_manifest import PackageRequirements, HarnessRequirement, PropertyRequirement

PACKAGE = PackageRequirements(
    "sample-net", "sample_net", "net",
    harnesses=(HarnessRequirement("checks::fit", "two slots", "valid indices", unwind=3, covers=("both",)),),
    properties=(PropertyRequirement("insert", "accepts", ("sample_net::insert",),
                                    ("sample_net::valid",), "free slot", "valid table"),),
)
'''

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.path = self.root / "scripts/test/verification/sample_net.py"
        self.path.parent.mkdir(parents=True)
        self.path.write_text(self.DECLARATION)
        (self.root / "net/src").mkdir(parents=True)
        (self.root / "net/src/lib.rs").write_text("fn insert() {}\n")

    def test_only_requested_manifest_is_loaded_and_bound(self):
        other = self.path.with_name("other.py")
        other.write_text("raise AssertionError('unselected manifest was evaluated')")
        req = load_requirements(self.root, "sample-net", "verus")
        doc = json.loads((FIXTURES / "verus-ax-memory-set.json").read_text())
        doc["func-details"] = {
            "sample_net::insert": {"obligation_proof_notes": ["accepts"], "failed_proof_notes": []},
            "sample_net::valid": {"obligation_proof_notes": [], "failed_proof_notes": []},
        }
        doc["verification-results"]["verified"] = 2
        ev = check_verus.evaluate_verus_documents([doc], req, [])
        self.assertEqual(ev.findings, [])
        self.assertEqual(ev.details["properties"][0]["production"], ["sample_net::insert"])
        other.write_text(self.DECLARATION.replace("sample-net", "other").replace("sample_net", "other")
                         .replace("accepts", "rejects"))
        another = load_requirements(self.root, "other", "verus")
        self.assertTrue(check_verus.evaluate_verus_documents([doc], another, []).findings)
        self.assertFalse(check_verus.evaluate_verus_documents(
            [doc], load_requirements(self.root, "sample-net", "verus"), []
        ).findings)
        doc["func-details"]["sample_net::valid"], doc["func-details"]["sample_net::insert"] = (
            doc["func-details"]["sample_net::insert"], doc["func-details"]["sample_net::valid"]
        )
        self.assertIn("missing", {c for c, _ in check_verus.evaluate_verus_documents([doc], req, []).findings})

    def test_kani_package_binds_assertion_cover_and_unwind_to_the_selected_harness(self):
        req = load_requirements(self.root, "sample-net", "kani")
        # Reuse the pinned schema, not a production declaration as the oracle.
        report = json.loads((FIXTURES / "kani-ax-memory-addr.json").read_text())
        report["project"]["crate_name"] = ["sample_net"]
        name = "checks::fit"
        relative = "net/src/checks.rs"
        source = self.root / relative
        header = "#[kani::proof]\n#[kani::unwind(3)]\n"
        source.write_text(header + "fn fit() { assert_eq!(count(), 2); }\n")
        meta = report["harness_metadata"][0]
        meta.update(pretty_name=name, crate_name="sample_net",
                    source={"file": relative, "start_line": 3, "end_line": 3})
        report["harness_metadata"] = [meta]
        for key in ("cbmc", "property_details", "error_details"):
            report[key] = [dict(report[key][0], harness_id=name)]
        comparison = {"id": 1, "function": "core::panicking::assert_failed_inner", "category": "assertion",
                      "description": "formatted assertion", "status": "Success"}
        cover = {"id": 2, "function": name, "category": "cover", "description": "both", "status": "Satisfied"}
        result = {"harness_id": name, "status": "Success", "checks": [comparison, cover]}
        report["verification_results"]["results"] = [result]
        report["verification_results"]["summary"].update(total_harnesses=1, executed=1, successful=1)
        sync_property_details(report)
        timestamp = dt.datetime.fromisoformat(report["metadata"]["timestamp"])

        def evaluate():
            return check_kani.evaluate_report(report, req, timestamp, self.root, finished=timestamp)

        self.assertEqual(evaluate().findings, [])
        with patch.dict(cover, description="other"):
            self.assertIn("missing", {c for c, _ in evaluate().findings})
        with patch.dict(meta, pretty_name="other::fit"):
            self.assertIn("missing", {c for c, _ in evaluate().findings})
        source.write_text(header.replace("(3)", "(2)") + "fn fit() { assert_eq!(count(), 2); }\n")
        self.assertIn("incomplete", {c for c, _ in evaluate().findings})
        source.write_text(header + "fn fit() { /* assert_eq!(count(), 2); */ count(); }\n")
        self.assertIn("incomplete", {c for c, _ in evaluate().findings})

    def test_manifest_rejects_unresolved_or_foreign_exclusions(self):
        for name in ("sample_net::<unknown>", "other::run", "sample_net", "sample_net::::run"):
            with self.subTest(target=name), self.assertRaises(CheckError):
                self.path.write_text(self.DECLARATION.replace("properties=(", f"exclusions=({name!r},), properties=("))
                load_requirements(self.root, "sample-net", "verus")

    def test_invalid_selections_fail_before_execution(self):
        for name in ("sample_net", "absent", "../sample-net", "sample.net", "/sample-net"):
            with self.subTest(name=name), self.assertRaises(CheckError):
                load_requirements(self.root, name, "kani")
        for old, new in (("sample-net", "wrong"), ('"net",', '"../net",'), ('"both",', '"both", "both"'),
                         ('"checks::fit",', '"",'), ("harnesses=(", "harnesses=(HarnessRequirement('checks::fit', 'one', 'none'), "),
                         ("harnesses=(", "harnesses=(), #"), ('"sample_net::insert"', '"other::insert"')):
            with self.subTest(new=new), self.assertRaises(CheckError):
                self.path.write_text(self.DECLARATION.replace(old, new))
                load_requirements(self.root, "sample-net", "kani")
        self.path.unlink()
        outside = self.root / "external.py"
        outside.write_text(self.DECLARATION)
        self.path.symlink_to(outside)
        with self.assertRaises(CheckError):
            load_requirements(self.root, "sample-net", "verus")

    def test_configured_solver_is_measured_before_verification(self):
        req = load_requirements(self.root, "sample-net", "verus")
        run = runner.Run(self.root, req, self.root, {"VERUS_Z3_PATH": sys.executable})
        with self.assertRaisesRegex(CheckError, r"(?i)z3"):
            check_verus.configure_z3(run)
        run.env["VERUS_Z3_PATH"] = str(self.root / "missing-z3")
        with self.assertRaisesRegex(CheckError, r"(?i)z3"):
            check_verus.configure_z3(run)

    def test_resolved_package_and_direct_vstd_must_match(self):
        req = load_requirements(self.root, "sample-net", "verus")
        root = self.root / "net"
        package = {"id": "net", "name": "sample-net", "version": "1.0.0",
                   "manifest_path": str(root / "Cargo.toml"),
                   "targets": [{"name": "sample_net", "kind": ["lib"], "src_path": str(root / "src/lib.rs")} ]}
        vstd = {"id": "vstd", "name": "vstd", "version": "0.0.0-2026-12-20-0236",
                "source": "registry+https://github.com/rust-lang/crates.io-index"}
        edge = {"name": "vstd", "pkg": "vstd", "dep_kinds": [{"kind": None}]}
        graph = {"workspace_members": ["net"], "workspace_root": str(self.root), "packages": [package, vstd],
                 "resolve": {"nodes": [{"id": "net", "deps": [edge]}]}}
        rows = f"0|sample-net v1.0.0 ({root})|verus\n1|vstd v0.0.0-2026-12-20-0236|alloc\n"

        def resolve(selected=req, tree=rows):
            with patch.object(manifests, "_cargo", side_effect=[json.dumps(graph), tree]):
                return manifests.cargo_configuration(self.root, {}, selected, "verus")

        self.assertEqual(resolve()["vstd"]["features"], ["alloc"])
        for selected in (replace(req, source_root="wrong"), replace(req, crate_name="other")):
            with self.assertRaisesRegex(CheckError, "source root"):
                resolve(selected)
        for item, key, value in ((edge, "pkg", "unrelated"), (vstd, "source", None), (vstd, "version", "0.0.0")):
            with patch.dict(item, {key: value}), self.assertRaisesRegex(CheckError, "vstd"):
                resolve()
        with self.assertRaisesRegex(CheckError, "vstd"):
            resolve(tree=rows.replace("alloc", "alloc,default,std"))
        with self.assertRaisesRegex(CheckError, "cannot identify"):
            resolve(tree="")

    def _git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=Fixture",
             "-c", "user.email=fixture@example.org", "-c", "commit.gpgSign=false", *args],
            cwd=self.root, text=True, stderr=subprocess.PIPE,
        ).strip()

    def _repository(self):
        self._git("init", "-q")
        (self.root / ".gitignore").write_text("/target/\n")
        self._git("add", "-f", "net", "scripts", ".gitignore")
        self._git("commit", "-qm", "fixture")

    def test_special_git_index_paths_are_rejected_before_verification(self):
        self._repository()
        path = self.root / "net/src/lib.rs"
        self._git("add", "-f", str(path.relative_to(self.root)))
        for flag in ("--assume-unchanged", "--skip-worktree"):
            with self.subTest(flag=flag):
                subprocess.run(["git", "update-index", flag, str(path.relative_to(self.root))],
                               cwd=self.root, check=True)
                report = runner._run(self.root, "kani", "sample-net", self.root,
                                     lambda run: self.fail("unexpected solver"))
                self.assertFalse(report["ok"])
                self.assertIn("assume-unchanged or skip-worktree", str(report["findings"]))
                subprocess.run(["git", "update-index", "--no-assume-unchanged", "--no-skip-worktree",
                                str(path.relative_to(self.root))], cwd=self.root, check=True)

    def test_submodule_checkout_and_dirty_contents_participate_in_snapshot(self):
        self._repository()
        with tempfile.TemporaryDirectory() as repo:
            self._git("-C", repo, "init", "-q")
            (Path(repo) / "file").write_text("original")
            self._git("-C", repo, "add", "-f", "file")
            self._git("-C", repo, "commit", "-qm", "original")
            self._git("-c", "protocol.file.allow=always", "submodule", "add", repo, "assets")
            self._git("commit", "-qm", "add submodule")
            self._git("config", "submodule.assets.ignore", "all")
            clean = runner.source_snapshot(self.root)
            self.assertFalse(clean["dirty"])
            asset = self.root / "assets/file"
            asset.write_text("first")
            first = runner.source_snapshot(self.root)
            self.assertTrue(first["dirty"])
            asset.write_text("second")
            second = runner.source_snapshot(self.root)
            self.assertNotEqual(first, second)
            self._git("-C", "assets", "commit", "-qam", "change content")
            committed = runner.source_snapshot(self.root)
            self.assertNotEqual(committed, clean)
            self.assertNotEqual(committed, second)
            self._git("-C", "assets", "checkout", "-q", "HEAD~1")
            self.assertEqual(runner.source_snapshot(self.root), clean)

    def test_two_successes_must_cover_distinct_tools_on_identical_inputs(self):
        self._repository()
        req = load_requirements(self.root, "sample-net", "verus")
        self.assertFalse(runner.source_snapshot(self.root)["dirty"])
        path = self.root / "Cargo.lock"
        path.write_text("first")
        snapshot = runner.source_snapshot(self.root)
        first = {"package": "sample-net", "ok": True, "tool": "kani", "source": snapshot}
        second = dict(first, tool="verus")
        self.assertTrue(runner.complete_proof_set(req, [first, second]))
        self.assertFalse(runner.complete_proof_set(req, [first, first]))
        self.assertFalse(runner.complete_proof_set(req, [first]))
        self.assertFalse(runner.complete_proof_set(req, [first, dict(second, ok=False)]))
        unknown = {"revision": "unknown", "dirty": True}
        self.assertFalse(runner.complete_proof_set(req, [dict(r, source=unknown) for r in (first, second)]))
        path.write_text("other")
        second["source"] = runner.source_snapshot(self.root)
        self.assertTrue(snapshot["dirty"] and second["source"]["dirty"])
        self.assertFalse(runner.complete_proof_set(req, [first, second]))

    def test_failure_keeps_this_runs_output_and_never_prints_success(self):
        self._repository()
        base = self.root / "target/formal-verification/kani"
        config = {"target": "x86_64-unknown-linux-gnu", "pointer_width": 64, "features": []}

        def invoke(verify):
            out = io.StringIO()
            with patch.object(runner, "WORKSPACE_ROOT", self.root), patch.object(runner, "cargo_configuration", return_value=config), \
                 contextlib.redirect_stderr(out), contextlib.redirect_stdout(out):
                status = runner.run_check("kani", verify, ["-p", "sample-net"])
            self.assertNotEqual(status, 0)
            self.assertNotIn("KANI_CHECK_PASSED", out.getvalue())
            self.assertIn("KANI_CHECK_FAILED", out.getvalue())
            return out.getvalue()

        def changed(run):
            run.execute([sys.executable, "-c", "print('run diagnostic')"])
            (self.root / "net/src/lib.rs").write_text("fn changed() {}")
            return []

        self.assertIn("inputs changed", invoke(changed))
        first, = base.iterdir()
        self.assertEqual((first / "stdout.log").read_text().strip(), "run diagnostic")
        report = json.loads((first / "report.json").read_text())
        self.assertFalse(report["ok"])
        self.assertNotEqual(report["source"], report["source_after"])

        def timeout(run):
            run.execute([sys.executable, "-c", "import signal; signal.pause()"])
            return []

        with patch.object(runner, "TIMEOUT", 0):
            self.assertIn("timed out", invoke(timeout))
        other, = set(base.iterdir()) - {first}
        self.assertIn("timed out", (other / "report.json").read_text())
        self.assertNotIn("run diagnostic", (other / "stdout.log").read_text())
        def failed(run):
            return [("incomplete", "insufficient unwind")] * 2 + [("counterexample", "bad offset")]

        failure = invoke(failed)
        self.assertIn("KANI_CHECK_FAILED [counterexample]", failure)
        self.assertEqual(failure.count("insufficient unwind"), 1)
        self.assertIn("bad offset", failure)

        with patch.object(Path, "replace", side_effect=OSError("no space")):
            self.assertIn("cannot save evidence", invoke(changed))

    def test_unknown_source_never_invokes_a_verifier(self):
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        report = runner._run(self.root, "kani", "sample-net", self.root, lambda run: self.fail("unexpected solver"))
        self.assertFalse(report["ok"])
        self.assertIn("cannot identify source", str(report["findings"]))

    def test_special_git_index_paths_never_report_a_clean_snapshot(self):
        self._repository()
        path = self.root / "net/src/lib.rs"
        self._git("add", "-f", str(path.relative_to(self.root)))
        subprocess.run(["git", "update-index", "--assume-unchanged", str(path.relative_to(self.root))],
                       cwd=self.root, check=True)
        with self.assertRaisesRegex(CheckError, "assume-unchanged or skip-worktree"):
            runner.source_snapshot(self.root)


if __name__ == "__main__":
    unittest.main()
