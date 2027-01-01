#!/usr/bin/env python3
import contextlib
import hashlib
import os
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest.mock import patch

from ci_images import IMAGES, STARRY, build_config, image_tag, matrix_images, resolve, reusable_archives
from ci_plan import PlanContext, build_main_plan

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]


def named_step_block(workflow: str, name: str) -> str:
    marker = f"      - name: {name}\n"
    start = workflow.index(marker)
    block = [marker]
    for line in workflow[start + len(marker):].splitlines(keepends=True):
        if line.startswith("      - "):
            break
        block.append(line)
    return "".join(block)


class ContainerTests(unittest.TestCase):
    def test_branch_plan_reuses_only_matching_archives_from_one_successful_push(self):
        repo = "owner/project"
        branch = "topic/images"
        env = dict(GITHUB_REPOSITORY=repo, GITHUB_REF="refs/heads/" + branch,
                   GITHUB_EVENT_NAME="push", GITHUB_RUN_ID="11")
        with tempfile.TemporaryDirectory() as directory, contextlib.chdir(directory):
            def git(*args):
                return subprocess.check_output(["git", *args], text=True).strip()

            def commit(path):
                Path(path).parent.mkdir(parents=True, exist_ok=True)
                Path(path).touch()
                git("add", ".")
                git("-c", "user.name=Test", "-c", "user.email=test@example.org", "-c", "commit.gpgSign=false",
                    "commit", "-qm", path)
                return git("rev-parse", "HEAD")

            git("init", "-q")
            run = dict(id=10, event="push", conclusion="success", head_branch=branch,
                       head_repository={"full_name": repo}, head_sha=commit("kernel.rs"),
                       path=".github/workflows/ci.yml")
            artifacts = [dict(name="ci-image-" + name, expired=name == "axvisor-lvz")
                         for name in IMAGES]

            def plan(missing=IMAGES, **overrides):
                with patch("ci_images.actions_api", side_effect=[
                        {"workflow_runs": [run]}, {"artifacts": artifacts}]):
                    return reusable_archives(missing, env | overrides)

            commit("tools/containers/starry/aarch64.toml")
            expected = set(IMAGES) - {"starry-aarch64", "axvisor-lvz"}
            self.assertEqual(plan(), {name: 10 for name in expected})
            self.assertEqual(plan(["base"]), {"base": 10})
            self.assertEqual(plan(["starry-x86_64"]), {})
            for event in ("pull_request", "workflow_dispatch"):
                self.assertEqual(plan(GITHUB_EVENT_NAME=event), {})
            for branch_name in ("dev", "main"):
                with patch.dict(run, head_branch=branch_name):
                    self.assertEqual(plan(GITHUB_REF="refs/heads/" + branch_name), {})
            for field, value in (("head_repository", {"full_name": "fork/project"}),
                                 ("head_branch", "other"), ("head_sha", "f" * 40),
                                 ("event", "pull_request"), ("conclusion", "failure"),
                                 ("id", 11), ("path", ".github/workflows/other.yml")):
                with self.subTest(field=field), patch.dict(run, {field: value}):
                    self.assertEqual(plan(), {})
            with patch.dict(artifacts[0], expired=True):
                self.assertEqual(plan(), {})
            commit("rust-toolchain.toml")
            self.assertEqual(plan(), {})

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
        dockerfile = (WORKSPACE_ROOT / "tools/containers/Dockerfile").read_text(encoding="utf-8")
        self.assertIn("riscv32-softmmu", dockerfile)
        check_env = (WORKSPACE_ROOT / "tools/containers/check-env.sh").read_text(encoding="utf-8")
        self.assertIn("command -v qemu-system-riscv32", check_env)

        workflow = (
            WORKSPACE_ROOT / ".github/workflows/reusable-check-matrix.yml"
        ).read_text(encoding="utf-8")
        self.assertIn(
            "OPENSBI_RISCV32_SHA256: "
            "997c7e351c9b3b361f4cfb0b8fa4bef2011005f3a30b8eb9b3cca91da8a2625a",
            workflow,
        )
        step = named_step_block(workflow, "Bootstrap riscv32 QEMU")
        self.assertIn("matrix.require_qemu_riscv32", step)
        self.assertIn(
            "fromJSON(inputs.images).refs[matrix.container_image]", step
        )
        self.assertNotIn("steps.image.outputs.ref", step)
        docker_step = named_step_block(workflow, "Run command")
        for expected in (
            "-e MATRIX_REQUIRE_QEMU_RISCV32",
            "-e OPENSBI_RISCV32_SHA256",
            "MATRIX_REQUIRE_QEMU_RISCV32: ${{ matrix.require_qemu_riscv32 }}",
            "opensbi-riscv32-generic-fw_dynamic.bin",
            "sha256sum --strict --check -",
            "riscv32 OpenSBI firmware is missing or empty",
        ):
            self.assertIn(expected, docker_step)
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])
        firmware_name = "opensbi-riscv32-generic-fw_dynamic.bin"
        valid_sha = hashlib.sha256(b"firmware").hexdigest()

        def bootstrap(
            root: Path,
            *,
            qemu: bool,
            firmware_content: str | None,
            download: str,
            apt_install: bool,
            sha: str,
        ):
            binaries = root / "bin"
            binaries.mkdir()
            firmware_dir = root / "qemu"
            calls = root / "apt-calls"
            curl_calls = root / "curl-calls"
            for tool in ("chmod", "mkdir", "mv", "rm", "sha256sum"):
                target = shutil.which(tool)
                assert target is not None
                (binaries / tool).symlink_to(target)
            if qemu:
                qemu_path = binaries / "qemu-system-riscv32"
                qemu_path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                qemu_path.chmod(0o755)
            apt = binaries / "apt-get"
            install = (
                f'  printf "#!/bin/sh\\nexit 0\\n" > "{binaries / "qemu-system-riscv32"}"\n'
                f'  chmod +x "{binaries / "qemu-system-riscv32"}"\n'
                if apt_install
                else "  :\n"
            )
            apt.write_text(
                "#!/bin/sh\n"
                f'echo "$*" >> "{calls}"\n'
                'if [ "${1:-}" = "install" ]; then\n'
                f"{install}"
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
                'done\n'
                f'printf "%s" "{download}" > "$output"\n',
                encoding="utf-8",
            )
            curl.chmod(0o755)
            if firmware_content is not None:
                firmware_dir.mkdir(parents=True, exist_ok=True)
                (firmware_dir / firmware_name).write_text(
                    firmware_content, encoding="utf-8"
                )
            result = subprocess.run(
                ["/bin/bash", "-euo", "pipefail", "-c", script],
                env={
                    **os.environ,
                    "PATH": str(binaries),
                    "QEMU_BIOS_DIR": str(firmware_dir),
                    "OPENSBI_RISCV32_SHA256": sha,
                },
                capture_output=True,
                text=True,
            )
            return result, firmware_dir / firmware_name, calls, curl_calls

        with tempfile.TemporaryDirectory() as temporary:
            result, firmware, calls, curl_calls = bootstrap(
                Path(temporary),
                qemu=True,
                firmware_content=None,
                download="firmware",
                apt_install=False,
                sha=valid_sha,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(calls.exists())
            self.assertEqual(firmware.read_text(), "firmware")
            self.assertIn(
                "v8.2.2/pc-bios/opensbi-riscv32-generic-fw_dynamic.bin",
                curl_calls.read_text(encoding="utf-8"),
            )

        with tempfile.TemporaryDirectory() as temporary:
            result, firmware, calls, curl_calls = bootstrap(
                Path(temporary),
                qemu=True,
                firmware_content="existing",
                download="firmware",
                apt_install=False,
                sha=valid_sha,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(calls.exists())
            self.assertFalse(curl_calls.exists())
            self.assertEqual(firmware.read_text(), "existing")

        with tempfile.TemporaryDirectory() as temporary:
            result, firmware, calls, curl_calls = bootstrap(
                Path(temporary),
                qemu=False,
                firmware_content=None,
                download="firmware",
                apt_install=True,
                sha=valid_sha,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                calls.read_text(encoding="utf-8").splitlines(),
                ["update", "install -y --no-install-recommends qemu-system-misc"],
            )
            self.assertEqual(firmware.read_text(), "firmware")
            self.assertIn(
                "v8.2.2/pc-bios/opensbi-riscv32-generic-fw_dynamic.bin",
                curl_calls.read_text(encoding="utf-8"),
            )

        with tempfile.TemporaryDirectory() as temporary:
            result, firmware, _, _ = bootstrap(
                Path(temporary),
                qemu=True,
                firmware_content=None,
                download="tampered",
                apt_install=False,
                sha=valid_sha,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "riscv32 OpenSBI firmware checksum mismatch", result.stderr
            )
            self.assertFalse(firmware.exists())
            self.assertFalse(
                firmware.with_name(firmware_name + ".download").exists()
            )

        with tempfile.TemporaryDirectory() as temporary:
            result, _, calls, curl_calls = bootstrap(
                Path(temporary),
                qemu=False,
                firmware_content=None,
                download="firmware",
                apt_install=False,
                sha=valid_sha,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "qemu-system-riscv32 is missing after package bootstrap",
                result.stderr,
            )
            self.assertEqual(
                calls.read_text(encoding="utf-8").splitlines(),
                ["update", "install -y --no-install-recommends qemu-system-misc"],
            )
            self.assertFalse(curl_calls.exists())

        with tempfile.TemporaryDirectory() as temporary:
            result, _, _, curl_calls = bootstrap(
                Path(temporary),
                qemu=True,
                firmware_content="",
                download="firmware",
                apt_install=False,
                sha=valid_sha,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "riscv32 OpenSBI firmware is missing or empty", result.stderr
            )
            self.assertFalse(curl_calls.exists())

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
            (root / "tools/containers/starry/aarch64.toml").write_text("revision = 2\n")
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
        requested = matrix_images(rows, ["tools/containers/formal-verification/check-env.sh"])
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
        self.assertEqual(images, set(STARRY))


if __name__ == "__main__":
    unittest.main()
