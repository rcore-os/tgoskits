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
from ci_images import IMAGES, STARRY, build_config, image_tag, matrix_images, resolve
from ci_plan import PlanContext, build_main_plan

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]


class ContainerTests(unittest.TestCase):
    def test_rebuilds_only_changed_node_and_descendants(self):
        def missing(*changed):
            def lookup(name, parent):
                return "" if name in changed else f"pinned-{name}"
            return set(resolve("auto", lookup)["missing"])

        self.assertEqual(missing(), set())
        self.assertEqual(missing("base"), set(IMAGES))
        self.assertEqual(missing("starry-x86_64"), {"starry-x86_64"})
        self.assertEqual(missing("axvisor-lvz"), {"axvisor-lvz"})
        self.assertNotEqual(image_tag("starry-aarch64", "one"), image_tag("starry-aarch64", "two"))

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
        self.assertIn("!steps.image.outputs.ref", step)
        docker_step = named_step_block(workflow, "Run command")
        self.assertIn("-e MATRIX_REQUIRE_QEMU_RISCV32", docker_step)
        self.assertIn("MATRIX_REQUIRE_QEMU_RISCV32: ${{ matrix.require_qemu_riscv32 }}", docker_step)
        self.assertIn("opensbi-riscv32-generic-fw_dynamic.bin", docker_step)
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])

        with tempfile.TemporaryDirectory() as temporary:
            binaries = Path(temporary) / "bin"
            binaries.mkdir()
            firmware_dir = Path(temporary) / "qemu"
            calls = Path(temporary) / "apt-calls"
            curl_calls = Path(temporary) / "curl-calls"
            for tool in ("mkdir",):
                (binaries / tool).symlink_to(f"/bin/{tool}")
            qemu = binaries / "qemu-system-riscv32"
            qemu.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            qemu.chmod(0o755)
            apt = binaries / "apt-get"
            apt.write_text(
                f'#!/bin/sh\necho "$*" >> "{calls}"\nexit 91\n',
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
            environment = {
                **os.environ,
                "PATH": str(binaries),
                "QEMU_BIOS_DIR": str(firmware_dir),
            }
            result = subprocess.run(
                ["/bin/bash", "-euo", "pipefail", "-c", script],
                env=environment,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(calls.exists())
            firmware = firmware_dir / "opensbi-riscv32-generic-fw_dynamic.bin"
            self.assertEqual(firmware.read_text(), "firmware")
            self.assertIn(
                "v8.2.2/pc-bios/opensbi-riscv32-generic-fw_dynamic.bin",
                curl_calls.read_text(encoding="utf-8"),
            )

            firmware.write_text("existing", encoding="utf-8")
            curl_calls.unlink()
            result = subprocess.run(
                ["/bin/bash", "-euo", "pipefail", "-c", script],
                env=environment,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(calls.exists())
            self.assertFalse(curl_calls.exists())
            self.assertEqual(firmware.read_text(), "existing")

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

    def test_workspace_dependency_changes_reuse_published_images(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for _, files in IMAGES.values():
                for path in files:
                    (root / path).parent.mkdir(parents=True, exist_ok=True)
                    (root / path).touch()

            def tag(name, parent):
                return image_tag(name, parent, root)

            published = resolve("auto", tag)["refs"]
            (root / "Cargo.lock").write_text("version = 4\n")

            def lookup(name, parent):
                return published[name] if tag(name, parent) == published[name] else ""

            self.assertEqual(resolve("auto", lookup)["missing"], [])
            (root / "container/starry/aarch64.toml").write_text("revision = 2\n")
            self.assertEqual(resolve("auto", lookup)["missing"], ["starry-aarch64"])

    def test_manual_selection_and_missing_parent(self):
        for target, expected in (
            ("base", {"base"}),
            ("both", {"base", "axvisor-lvz"}),
            ("formal-verification", {"formal-verification"}),
            ("starry", set(STARRY)),
            ("all", set(IMAGES)),
        ):
            with self.subTest(target=target):
                plan = resolve(target, lambda name, _: name)
                self.assertEqual(set(plan["missing"]), expected)
        self.assertEqual(resolve("starry-riscv64", lambda *_: "")["missing"],
                         ["base", "starry-riscv64"])

    def test_nightly_only_requires_images_for_container_checks(self):
        def unavailable(name, parent):
            return ""

        requested = matrix_images([{"container_image": ""}], ())
        plan = resolve("nightly", unavailable, requested=requested)
        self.assertEqual(plan["refs"], {})
        self.assertEqual(resolve("nightly", unavailable, requested=requested,
                                 allow_temporary_base=True)["missing"], [])
        requested = matrix_images([{"container_image": "base"}], ())
        self.assertEqual(resolve("nightly", unavailable, requested=requested,
                                 allow_temporary_base=True)["missing"], ["base"])
        with self.assertRaises(RuntimeError):
            resolve("nightly", unavailable, requested=requested)

    def test_only_consumed_or_edited_images_are_prepared(self):
        rows = [{"container_image": ""}, {"container_image": "base"}]
        requested = matrix_images(rows, ["Cargo.lock"])
        self.assertEqual(resolve("auto", lambda *_: "", requested=requested)["missing"], ["base"])
        rows.append({"container_image": "starry-riscv64"})
        requested = matrix_images(rows, ["container/formal-verification/check-env.sh"])
        plan = resolve("auto", lambda *_: "", requested=requested)
        self.assertEqual(plan["starry"], ["starry-riscv64"])
        self.assertEqual(set(plan["derived"]), {"formal-verification", "starry-riscv64"})
        self.assertEqual(resolve("auto", lambda *_: "", requested=[])["missing"], [])

    def test_untrusted_builds_cannot_publish(self):
        for ref, event in (("refs/heads/dev", "pull_request"), ("refs/heads/topic", "push")):
            env = dict(GITHUB_REF=ref, GITHUB_EVENT_NAME=event)
            with self.assertRaises(ValueError):
                build_config("base", dict(env, PUBLISH="true"))
            build_config("base", dict(env, PUBLISH="false"))
        for branch in ("dev", "main"):
            build_config("base", dict(PUBLISH="true", GITHUB_REF="refs/heads/" + branch,
                                      GITHUB_EVENT_NAME="push"))

    def test_guest_architecture_selects_prebuilt_environment(self):
        plan = build_main_plan(PlanContext(repository="rcore-os/tgoskits",
                                           repository_owner="rcore-os", event_name="push"))
        images = {row["container_image"] for row in plan["starry_matrix"]["include"]
                  if "starry test qemu" in row["command"]}
        self.assertEqual(images, set(STARRY) | {"base"})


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
