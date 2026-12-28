import os
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

from tools.ci.check_ci_routing import check_mirrored_payload_consistency, list_items_in_order, mapping_block

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
CI_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/jenkins-ci.yml"


sys.path.insert(0, str(WORKSPACE_ROOT / "scripts/jenkins/planning"))
from cargo_command import cargo_commands
import matrix


IVSHMEM_SHELL_BOUNDARIES = (
    ("prepare start", "prepare_check() {\\n", b"prepare_check() {\n"),
    ("middle newline", "device=\\n    for", b"device=\n    for"),
    ("prepare end", "}\\nprepare_check", b"}\nprepare_check"),
    ("wrapper if", "\\nif [ ! -x", b"\nif [ ! -x"),
)


def ivshmem_shell_byte_violations(source: str) -> list[str]:
    """Check only detach bytes and selected newline boundaries in shell_cmd."""
    document = tomllib.loads(source)
    commands = [
        step["shell_cmd"].encode("utf-8")
        for step in document["shell_check_steps"]
        if "shell_cmd" in step
    ]
    violations = []
    if [command for command in commands if b"\x18" in command] != [b"\x18h"] * 3:
        violations.append("detach bytes")
    for label, _, decoded_boundary in IVSHMEM_SHELL_BOUNDARIES:
        if not any(decoded_boundary in command for command in commands):
            violations.append(label)
    return violations


class BoardBenchmarkRoutingTests(unittest.TestCase):
    def test_ivshmem_benchmark_selects_both_guests_with_intact_shell_commands(self):
        # Exercise the board template even while the lab has no Orange Pi.
        folder = Path("scripts/jenkins/checks/benchmarks/axvisor")
        source = (WORKSPACE_ROOT / folder / "boards.toml").read_text()
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / folder).mkdir(parents=True)
            (Path(tmp) / folder / "boards.toml").write_text(
                "\n".join(line.removeprefix("# ") for line in source.splitlines())
            )
            checks = matrix.catalog("benchmarks", workspace=Path(tmp))
        [check] = [c for c in checks if c["id"] == "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem"]
        [argv] = cargo_commands(check["command"])
        selected = argv[argv.index("--test-case") + 1].split(",")
        self.assertEqual(selected, ["ivshmem-benchmark", "ivshmem-latency"])
        [suite] = check["suite"]
        self.assertEqual(suite["cases"], [f"board-{suite['board']}/{name}" for name in selected])
        for name in suite["cases"]:
            with self.subTest(case=name):
                folder = WORKSPACE_ROOT / "tests/benchmarks/axvisor" / name
                source = (folder / f"board-{suite['board']}.toml").read_text(encoding="utf-8")
                self.assertEqual(ivshmem_shell_byte_violations(source), [])

                detach_source = source.replace("\\u0018h", "\\\\u0018h", 1)
                self.assertNotEqual(detach_source, source)
                self.assertEqual(
                    ivshmem_shell_byte_violations(detach_source),
                    ["detach bytes"],
                )

                for label, toml_boundary, _ in IVSHMEM_SHELL_BOUNDARIES:
                    broken_newline = source.replace(
                        toml_boundary,
                        toml_boundary.replace("\\", "\\\\"),
                        1,
                    )
                    self.assertNotEqual(broken_newline, source)
                    self.assertEqual(
                        ivshmem_shell_byte_violations(broken_newline),
                        [label],
                    )


class MirroredPayloadTests(unittest.TestCase):
    def test_shared_payload_discovery_does_not_need_case_names(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            smoke = root / "apps/starry/generated-case"
            benchmark = root / "tests/benchmarks/starry/generated-case"
            smoke.mkdir(parents=True)
            benchmark.mkdir(parents=True)
            (smoke / "payload.sh").write_text("same\n", encoding="utf-8")
            (benchmark / "payload.sh").write_text("same\n", encoding="utf-8")
            # Even byte-identical copies can drift. The benchmark owns the file.
            self.assertTrue(check_mirrored_payload_consistency(root))
            (smoke / "payload.sh").unlink()
            (smoke / "payload.sh").symlink_to(os.path.relpath(benchmark / "payload.sh", smoke))
            self.assertEqual(check_mirrored_payload_consistency(root), [])
            (benchmark / "payload.sh").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("generated-case/payload.sh", errors[0])

            (benchmark / "payload.sh").write_text("changed\n", encoding="utf-8")
            (smoke / "payload.sh").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("missing mirrored benchmark payload file", errors[0])

    def test_shared_build_configuration_must_remain_consistent(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            smoke = root / "apps/starry/generated-case"
            benchmark = root / "tests/benchmarks/starry/generated-case"
            smoke.mkdir(parents=True)
            benchmark.mkdir(parents=True)
            build = "build-x86_64-unknown-none.toml"
            (smoke / build).symlink_to(os.path.relpath(benchmark / build, smoke))
            (benchmark / "build-x86_64-unknown-none.toml").write_text(
                "features = []\n", encoding="utf-8"
            )
            (smoke / "qemu-x86_64.toml").write_text("{}\n", encoding="utf-8")
            (benchmark / "qemu-x86_64-benchmark.toml").write_text(
                "{}\n", encoding="utf-8"
            )

            self.assertEqual(check_mirrored_payload_consistency(root), [])
            (smoke / build).unlink()
            (smoke / build).write_text(
                "features = ['changed']\n", encoding="utf-8"
            )
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("build-x86_64-unknown-none.toml", errors[0])
            (benchmark / "build-x86_64-unknown-none.toml").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("missing mirrored benchmark payload file", errors[0])


class ReleaseRoutingTests(unittest.TestCase):
    def test_development_does_not_attempt_publication(self):
        checks = WORKSPACE_ROOT / "scripts/jenkins/checks/common/formatting.toml"
        for check in tomllib.loads(checks.read_text())["check"]:
            self.assertNotIn("cargo publish", check["command"])
            self.assertNotIn("release-plz", check["command"])

        prepare = CI_WORKFLOW.with_name("release-pr.yml").read_text()
        self.assertEqual(mapping_block(prepare, "on", 0).strip(), "workflow_dispatch:")
        self.assertIn("github.ref == 'refs/heads/dev'", prepare)
        self.assertIn("github.repository == 'rcore-os/tgoskits'", prepare)
        self.assertIn("command: release-pr", prepare)
        self.assertNotIn("CARGO_REGISTRY_TOKEN", prepare)

    def test_main_always_checks_the_merge_and_only_publishes_after_success(self):
        workflow = CI_WORKFLOW.with_name("release-plz.yml").read_text()
        events = mapping_block(workflow, "on", 0)
        for event in ("push", "pull_request"):
            trigger = mapping_block(events, event, 2)
            self.assertEqual(list_items_in_order(trigger, "branches", 4), ["main"])
            self.assertNotIn("paths", trigger)
        self.assertNotIn("workflow_dispatch", events)
        check = mapping_block(workflow, "preflight", 2)
        self.assertIn("tools/ci/check_release.py", check)
        self.assertIn("cargo publish --workspace --dry-run --no-verify", check)
        self.assertIn("dry_run: true", check)
        self.assertNotIn("CARGO_REGISTRY_TOKEN", check)
        self.assertNotIn(": write", check)
        publish = mapping_block(workflow, "publish", 2)
        self.assertIn("needs: preflight", publish)
        self.assertIn("github.event_name == 'push'", publish)
        self.assertIn("github.ref == 'refs/heads/main'", publish)
        self.assertIn("github.repository == 'rcore-os/tgoskits'", publish)
        self.assertIn("CARGO_REGISTRY_TOKEN", publish)
        self.assertNotIn("always()", publish)
