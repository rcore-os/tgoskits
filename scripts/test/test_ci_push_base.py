#!/usr/bin/env python3

import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from scripts.test.ci_push_base import select_base
from scripts.test.test_ci_routing import workflow_step_script


class PushBaseTests(unittest.TestCase):
    def test_only_current_same_repository_open_requests_supply_a_unique_base(self):
        repository = "owner/project"
        head, base = "a" * 40, "b" * 40
        request = {
            "state": "open",
            "head": {"ref": "topic", "sha": head, "repo": {"full_name": repository}},
            "base": {"sha": base, "repo": {"full_name": repository}},
        }
        self.assertEqual(select_base([[request], [copy.deepcopy(request)]], repository,
                                     "refs/heads/topic", head), base)
        for field, value in [("state", "closed"), ("head.sha", "c" * 40),
                             ("head.ref", "other"), ("head.repo.full_name", "other/project"),
                             ("base.repo.full_name", "other/project"), ("base.sha", "invalid")]:
            with self.subTest(field=field):
                invalid = copy.deepcopy(request)
                target = invalid
                parts = field.split(".")
                for part in parts[:-1]:
                    target = target[part]
                target[parts[-1]] = value
                self.assertIsNone(select_base([[invalid]], repository, "refs/heads/topic", head))
        other = copy.deepcopy(request)
        other["base"]["sha"] = "d" * 40
        self.assertIsNone(select_base([[request, other]], repository, "refs/heads/topic", head))
        for git_ref in ["refs/heads/main", "refs/heads/dev", "refs/tags/v1", ""]:
            self.assertIsNone(select_base([[request]], repository, git_ref, head))

    def test_topic_push_uses_the_current_pr_base_instead_of_the_previous_push(self):
        script = workflow_step_script("Resolve incremental base revision")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fixture = root / "pulls.json"
            base = "b" * 40
            fixture.write_text(json.dumps([[{
                "state": "open", "head": {"ref": "topic", "sha": "a" * 40,
                    "repo": {"full_name": "owner/project"}},
                "base": {"sha": base, "repo": {"full_name": "owner/project"}},
            }]]))
            for name, text in {
                "gh": '#!/bin/sh\ncat "$PR_FIXTURE"\n',
                "git": '#!/bin/sh\nexit 0\n',
            }.items():
                path = root / name
                path.write_text(text)
                path.chmod(0o755)
            env = os.environ.copy()
            env.update(PATH=str(root) + os.pathsep + env["PATH"], PR_FIXTURE=str(fixture),
                       EVENT_NAME="push", GIT_REF="refs/heads/topic", HEAD_SHA="a" * 40,
                       GITHUB_REPOSITORY="owner/project", GITHUB_REPOSITORY_OWNER="owner",
                       PUSH_BEFORE_SHA="c" * 40, PR_BASE_SHA="", SINCE_SHA="",
                       GITHUB_OUTPUT=str(root / "output"))
            result = subprocess.run(["bash", "-c", script], env=env, text=True,
                                    capture_output=True, cwd=Path(__file__).resolve().parents[2])
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((root / "output").read_text(), "since_ref=" + base + "\n")


if __name__ == "__main__":
    unittest.main()
