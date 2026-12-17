#!/usr/bin/env python3

import os
import re
import subprocess
import tempfile
import textwrap
import tomllib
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

    def test_container_provides_and_bootstraps_riscv32_qemu(self) -> None:
        dockerfile = (WORKSPACE_ROOT / "container/Dockerfile").read_text(encoding="utf-8")
        self.assertIn("riscv32-softmmu", dockerfile)
        check_env = (WORKSPACE_ROOT / "container/check-env.sh").read_text(encoding="utf-8")
        self.assertIn("command -v qemu-system-riscv32", check_env)

        workflow = (
            WORKSPACE_ROOT / ".github/workflows/reusable-check-matrix.yml"
        ).read_text(encoding="utf-8")
        step = named_step_block(workflow, "Bootstrap riscv32 QEMU")
        self.assertIn("matrix.require_qemu_riscv32", step)
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])

        with tempfile.TemporaryDirectory() as temporary:
            binaries = Path(temporary) / "bin"
            binaries.mkdir()
            for tool in ("qemu-system-riscv32",):
                path = binaries / tool
                path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                path.chmod(0o755)
            calls = Path(temporary) / "apt-calls"
            apt = binaries / "apt-get"
            apt.write_text(
                f'#!/bin/sh\necho "$*" >> "{calls}"\nexit 91\n',
                encoding="utf-8",
            )
            apt.chmod(0o755)
            result = subprocess.run(
                ["/bin/bash", "-euo", "pipefail", "-c", script],
                env={**os.environ, "PATH": str(binaries)},
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(calls.exists())

        with tempfile.TemporaryDirectory() as temporary:
            binaries = Path(temporary) / "bin"
            binaries.mkdir()
            firmware_dir = Path(temporary) / "qemu"
            calls = Path(temporary) / "apt-calls"
            curl_calls = Path(temporary) / "curl-calls"
            for tool in ("mkdir", "chmod"):
                (binaries / tool).symlink_to(f"/bin/{tool}")
            apt = binaries / "apt-get"
            apt.write_text(
                "#!/bin/sh\n"
                f'echo "$*" >> "{calls}"\n'
                'if [ "${1:-}" = "install" ]; then\n'
                f'  printf "#!/bin/sh\\nexit 0\\n" > "{binaries / "qemu-system-riscv32"}"\n'
                f'  chmod +x "{binaries / "qemu-system-riscv32"}"\n'
                "fi\n"
                "exit 0\n",
                encoding="utf-8",
            )
            apt.chmod(0o755)
            curl = binaries / "curl"
            curl.write_text(
                "#!/bin/sh\n"
                f'echo "$*" >> "{curl_calls}"\n'
                'while [ "$#" -gt 0 ]; do\n'
                '  if [ "$1" = "-o" ]; then\n'
                '    output="$2"\n'
                '    shift 2\n'
                '    continue\n'
                '  fi\n'
                '  shift\n'
                "done\n"
                'printf firmware > "$output"\n',
                encoding="utf-8",
            )
            curl.chmod(0o755)
            result = subprocess.run(
                ["/bin/bash", "-euo", "pipefail", "-c", script],
                env={
                    **os.environ,
                    "PATH": str(binaries),
                    "QEMU_BIOS_DIR": str(firmware_dir),
                },
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                calls.read_text(encoding="utf-8").splitlines(),
                ["update", "install -y --no-install-recommends qemu-system-misc"],
            )
            self.assertEqual(
                (firmware_dir / "opensbi-riscv32-generic-fw_dynamic.bin").read_text(),
                "firmware",
            )
            self.assertIn("v8.2.2/pc-bios/opensbi-riscv32-generic-fw_dynamic.bin", curl_calls.read_text())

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


class ContainerQemuCoverageTests(unittest.TestCase):
    def suite_qemu_architectures(self) -> set[str]:
        checks_root = WORKSPACE_ROOT / ".github/ci/checks"
        architectures: set[str] = set()
        for manifest in sorted(checks_root.glob("*.toml")):
            document = tomllib.loads(manifest.read_text(encoding="utf-8"))
            for check in document.get("check", []):
                for suite in check.get("suite", []) or []:
                    if not suite.get("kind", "").endswith("-qemu"):
                        continue
                    arch = suite.get("arch")
                    self.assertIsInstance(
                        arch,
                        str,
                        f"{manifest}: QEMU suite in {check.get('id')} must declare arch",
                    )
                    architectures.add(arch)
        return architectures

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
        softmmu = {
            target.removesuffix("-softmmu")
            for target in targets
            if target.endswith("-softmmu")
        }
        check_env = (WORKSPACE_ROOT / "container/check-env.sh").read_text(
            encoding="utf-8"
        )
        self.assertIn("rust-src", check_env)
        match = re.search(
            r'for arch in ([^;\n]+); do\s*\n\s*command -v "qemu-system-\$arch"',
            check_env,
        )
        self.assertIsNotNone(
            match, 'container/check-env.sh must preflight qemu-system-$arch'
        )
        assert match is not None
        preflighted = set(match.group(1).split())

        required = self.suite_qemu_architectures()
        self.assertTrue(required, "CI checks must register QEMU suites")
        for arch in sorted(required):
            with self.subTest(arch=arch):
                self.assertIn(
                    f"{arch}-softmmu",
                    targets,
                    "container/Dockerfile must build the QEMU system emulator for every "
                    "registered QEMU suite architecture",
                )
                self.assertIn(
                    arch,
                    preflighted,
                    "container/check-env.sh must preflight every registered QEMU suite arch",
                )
        self.assertEqual(
            softmmu,
            required,
            "container/Dockerfile QEMU system targets must match registered QEMU suite "
            "architectures",
        )
        self.assertEqual(
            preflighted,
            required,
            "container/check-env.sh QEMU preflight arches must match registered QEMU suite "
            "architectures",
        )


if __name__ == "__main__":
    unittest.main()
