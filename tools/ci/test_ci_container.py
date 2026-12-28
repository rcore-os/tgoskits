#!/usr/bin/env python3
import contextlib
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ci_images import IMAGES, STARRY, build_config, image_tag, matrix_images, resolve, reusable_archives
from ci_plan import PlanContext, build_main_plan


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
        for path in ("tools/containers/Dockerfile", ".github/actions/load-container/action.yml",
                     ".github/workflows/container-prepare.yml", "tools/ci/ci_images.py"):
            with self.subTest(path=path):
                self.assertEqual(set(matrix_images([], [path])), set(IMAGES))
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
