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
    def resolve_targets(self, **inputs: str) -> dict[str, str]:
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
            return dict(line.split("=", 1) for line in output.read_text().splitlines())

    def test_changed_base_rebuilds_its_derived_image(self) -> None:
        for base, derived in (("false", "false"), ("false", "true"), ("true", "false")):
            with self.subTest(base=base, derived=derived):
                targets = self.resolve_targets(FILTER_BASE=base, FILTER_AXVISOR=derived)
                self.assertEqual(targets["base"], base)
                self.assertEqual(targets["axvisor"], "true" if "true" in (base, derived) else "false")
                self.assertEqual(targets["any"], targets["axvisor"])

    def test_manual_selection_preserves_explicit_targets_and_branch_gate(self) -> None:
        for target, expected in (
            ("base", ("true", "false")),
            ("axvisor-lvz", ("false", "true")),
            ("both", ("true", "true")),
        ):
            with self.subTest(target=target):
                targets = self.resolve_targets(EVENT_NAME="workflow_dispatch", MANUAL_TARGET=target)
                self.assertEqual((targets["base"], targets["axvisor"]), expected)
        targets = self.resolve_targets(EVENT_NAME="workflow_dispatch", REF_NAME="feature")
        self.assertEqual(targets["any"], "false")


class ContainerQemuCoverageTests(unittest.TestCase):
    def test_registered_qemu_archs_are_built_and_preflighted(self) -> None:
        dockerfile = (WORKSPACE_ROOT / "container/Dockerfile").read_text(
            encoding="utf-8"
        )
        target_line = next(
            line for line in dockerfile.splitlines() if "--target-list=" in line
        )
        targets = set(
            target_line.split("--target-list=", 1)[1].split()[0].split(",")
        )
        check_env = (WORKSPACE_ROOT / "container/check-env.sh").read_text(
            encoding="utf-8"
        )
        self.assertIn("rust-src", check_env)
        self.assertIn(
            "for arch in aarch64 riscv32 riscv64 loongarch64 x86_64; do", check_env
        )
        self.assertIn('command -v "qemu-system-$arch"', check_env)
        for arch in ("aarch64", "riscv32", "riscv64", "loongarch64", "x86_64"):
            with self.subTest(arch=arch):
                self.assertIn(f"{arch}-softmmu", targets)


if __name__ == "__main__":
    unittest.main()
