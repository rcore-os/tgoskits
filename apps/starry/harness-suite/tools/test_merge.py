#!/usr/bin/env python3
"""Regression tests for tools/merge.py's required-dimension gate.

Run: python3 tools/test_merge.py

The merge must refuse to report success when a `required` agent lacks a PASS
on D1_FS/D2_SHELL or when a declared capability (caps) skips: #3412 requires
the two dimensions to PASS and the covered decision requires every declared
capability to PASS. Undeclared dimensions may SKIP.
"""

import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
MERGE = os.path.join(HERE, "merge.py")

STATUS_TO_SUMMARY = {"PASS": "passed", "SKIP": "skipped", "FAIL": "failed"}


def dim_row(dim, status, detail="test detail"):
    return {
        "id": dim,
        "status": status,
        "elapsed_ms": 1,
        "requests": 0,
        "tool_calls": 0,
        "tool_results": 0,
        "tool_errors": 0,
        "detail": detail,
    }


def make_doc(rows, agent="fake", tier="required", caps=None):
    if caps is None:
        caps = ["D1_FS", "D2_SHELL"]
    counts = {"passed": 0, "skipped": 0, "failed": 0}
    for row in rows:
        counts[STATUS_TO_SUMMARY[row["status"]]] += 1
    doc = {
        "agent": agent,
        "results": rows,
        "summary": counts,
    }
    if tier is not None:
        doc["tier"] = tier
    if caps is not None:
        doc["caps"] = caps
    return doc


class MergeGateTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.out = os.path.join(self.temp.name, "matrix.json")

    def write_input(self, name, doc):
        path = os.path.join(self.temp.name, name)
        with open(path, "w", encoding="utf-8") as handle:
            json.dump(doc, handle)
        return path

    def run_merge(self, inputs):
        return subprocess.run(
            [sys.executable, MERGE, "--out", self.out, *inputs],
            capture_output=True,
            text=True,
        )

    def test_missing_required_dimension_fails(self):
        rows = [dim_row("D2_SHELL", "PASS")]
        result = self.run_merge([self.write_input("a.json", make_doc(rows))])
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_skip_on_required_dimension_fails(self):
        rows = [dim_row("D1_FS", "SKIP"), dim_row("D2_SHELL", "PASS")]
        result = self.run_merge([self.write_input("a.json", make_doc(rows))])
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        # Like a FAIL row, a gate violation still writes the matrix: CI needs
        # the failing rows to inspect.
        self.assertTrue(os.path.exists(self.out), "matrix must still be written")

    def test_skip_on_declared_capability_fails(self):
        rows = [
            dim_row("D1_FS", "PASS"),
            dim_row("D2_SHELL", "PASS"),
            dim_row("D3_SEARCH", "SKIP", "missing tool"),
        ]
        result = self.run_merge(
            [self.write_input("a.json", make_doc(rows, caps=["D1_FS", "D2_SHELL", "D3_SEARCH"]))]
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_undeclared_skip_still_passes(self):
        rows = [
            dim_row("D1_FS", "PASS"),
            dim_row("D2_SHELL", "PASS"),
            dim_row("D4_GIT", "SKIP", "not declared"),
        ]
        result = self.run_merge([self.write_input("a.json", make_doc(rows))])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(os.path.exists(self.out), "matrix must be written")

    def test_document_without_tier_and_caps_is_invalid(self):
        rows = [
            dim_row("D1_FS", "PASS"),
            dim_row("D2_SHELL", "PASS"),
        ]
        old_schema = make_doc(rows, tier=None, caps=None)
        self.assertNotIn("tier", old_schema)
        result = self.run_merge([self.write_input("a.json", old_schema)])
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_fail_row_fails(self):
        rows = [
            dim_row("D1_FS", "PASS"),
            dim_row("D2_SHELL", "PASS"),
            dim_row("D5_NET", "FAIL", "assertion"),
        ]
        result = self.run_merge([self.write_input("a.json", make_doc(rows))])
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_stale_output_is_removed_on_refusal(self):
        with open(self.out, "w", encoding="utf-8") as handle:
            handle.write("stale")
        bad = make_doc([dim_row("D1_FS", "PASS")])
        bad["summary"] = {"passed": 9, "skipped": 0, "failed": 0}
        result = self.run_merge([self.write_input("a.json", bad)])
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(os.path.exists(self.out), "stale matrix must be removed")

    def test_valid_matrix_still_passes(self):
        rows = [
            dim_row("D1_FS", "PASS"),
            dim_row("D2_SHELL", "PASS"),
            dim_row("D3_SEARCH", "PASS"),
            dim_row("D4_GIT", "SKIP", "not declared"),
        ]
        result = self.run_merge(
            [self.write_input("a.json", make_doc(rows, caps=["D1_FS", "D2_SHELL", "D3_SEARCH"]))]
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(os.path.exists(self.out))


if __name__ == "__main__":
    unittest.main()
