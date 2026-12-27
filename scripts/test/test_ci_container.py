#!/usr/bin/env python3
import json
import unittest

from ci_images import IMAGES, STARRY, image_tag, jobs, resolve
from ci_plan import PlanContext, build_main_plan


class ContainerTests(unittest.TestCase):
    def test_rebuilds_only_changed_node_and_descendants(self):
        def missing(*changed):
            def lookup(name, parent):
                return "" if name in changed else f"pinned-{name}"
            return set(resolve("auto", lookup)["missing"])

        self.assertEqual(missing(), set())
        self.assertEqual(missing("base"), set(IMAGES))
        self.assertEqual(missing("starry-deps"), {"starry-deps", *STARRY})
        self.assertEqual(missing("starry-x86_64"), {"starry-x86_64"})
        self.assertEqual(missing("axvisor-lvz"), {"axvisor-lvz"})
        self.assertNotEqual(image_tag("starry-aarch64", "one"), image_tag("starry-aarch64", "two"))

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
                         ["base", "starry-deps", "starry-riscv64"])
        self.assertEqual(resolve("nightly", lambda *_: "", allow_temporary_base=True)["missing"], ["base"])
        with self.assertRaises(RuntimeError):
            resolve("nightly", lambda *_: "")

    def test_untrusted_builds_cannot_publish(self):
        plan = resolve("auto", lambda *_: "")
        inputs = dict(IMAGES=json.dumps(plan), GROUP="starry", PUBLISH="true")
        for ref, event in (("refs/heads/dev", "pull_request"), ("refs/heads/topic", "push")):
            env = dict(inputs, GITHUB_REF=ref, GITHUB_EVENT_NAME=event)
            with self.assertRaises(ValueError):
                jobs(env)
            result = jobs(dict(env, PUBLISH="false"))
            self.assertEqual(result["publish"], "false")
            self.assertEqual(result["deps"], "true")
            self.assertEqual({row["name"] for row in json.loads(result["leaves"])}, set(STARRY))
        for branch in ("dev", "main"):
            result = jobs(dict(inputs, GITHUB_REF="refs/heads/" + branch, GITHUB_EVENT_NAME="push"))
            self.assertEqual(result["publish"], "true")

    def test_guest_architecture_selects_offline_environment(self):
        plan = build_main_plan(PlanContext(repository="rcore-os/tgoskits",
                                           repository_owner="rcore-os", event_name="push"))
        images = {row["container_image"] for row in plan["starry_matrix"]["include"]
                  if "starry test qemu" in row["command"]}
        self.assertEqual(images, set(STARRY))


if __name__ == "__main__":
    unittest.main()
