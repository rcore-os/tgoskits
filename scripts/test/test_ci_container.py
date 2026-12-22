#!/usr/bin/env python3

import os
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

from check_ci_routing import named_step_block

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]


class ContainerPublishTests(unittest.TestCase):
    def assert_targets(self, expected: set[str], **inputs: str) -> None:
        workflow = (
            WORKSPACE_ROOT / ".github/workflows/container-publish.yml"
        ).read_text(encoding="utf-8")
        step = named_step_block(workflow, "Resolve publish targets")
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "output"
            environment = {
                **os.environ,
                "EVENT_NAME": "push",
                "REF_NAME": "dev",
                "MANUAL_TARGET": "both",
                "FILTER_BASE": "false",
                "FILTER_AXVISOR": "false",
                "FILTER_FORMAL": "false",
                "GITHUB_REPOSITORY": "Example/Project",
                "GITHUB_OUTPUT": str(output),
                **inputs,
            }
            subprocess.run(
                ["bash", "-euo", "pipefail", "-c", script],
                env=environment,
                check=True,
                capture_output=True,
                text=True,
            )
            targets = dict(line.split("=", 1) for line in output.read_text().splitlines())
        for target in ("base", "axvisor", "formal"):
            self.assertEqual(targets[target], "true" if target in expected else "false", target)
        self.assertEqual(targets["any"], "true" if expected else "false")

    def test_changed_base_rebuilds_lvz_but_not_formal_verification(self) -> None:
        for filters, expected in (
            ({}, set()),
            ({"FILTER_BASE": "true"}, {"base", "axvisor"}),
            ({"FILTER_AXVISOR": "true"}, {"axvisor"}),
            ({"FILTER_FORMAL": "true"}, {"formal"}),
            ({"FILTER_BASE": "true", "FILTER_FORMAL": "true"}, {"base", "axvisor", "formal"}),
        ):
            with self.subTest(filters=filters):
                self.assert_targets(expected, **filters)

    def test_manual_selection_preserves_explicit_targets_and_branch_gate(self) -> None:
        for target, expected in (
            ("base", {"base"}),
            ("axvisor-lvz", {"axvisor"}),
            ("both", {"base", "axvisor"}),
            ("formal-verification", {"formal"}),
            ("all", {"base", "axvisor", "formal"}),
        ):
            with self.subTest(target=target):
                self.assert_targets(expected, EVENT_NAME="workflow_dispatch", MANUAL_TARGET=target)
        self.assert_targets(set(), EVENT_NAME="workflow_dispatch", REF_NAME="feature", MANUAL_TARGET="all")


if __name__ == "__main__":
    unittest.main()
