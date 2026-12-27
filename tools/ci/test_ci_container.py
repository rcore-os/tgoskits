#!/usr/bin/env python3
import tempfile
import unittest
from pathlib import Path

from ci_images import IMAGES, STARRY, build_config, image_tag, matrix_images, resolve
from ci_plan import PlanContext, build_main_plan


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
