#!/usr/bin/env python3

import copy
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest

from scripts.test.ci_push_base import select_base
from scripts.test import ci_impact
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


    def test_topic_history_covers_every_commit_or_keeps_the_full_plan(self):
        script = workflow_step_script("Resolve incremental base revision")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            upstream, checkout, binaries = [root / name for name in ("upstream", "checkout", "bin")]
            binaries.mkdir()
            (binaries / "gh").write_text('#!/bin/sh\ncat "$PR_FIXTURE"\n')
            (binaries / "gh").chmod(0o755)

            def git(*args, cwd=upstream):
                return subprocess.check_output(["git", *args], cwd=cwd, stderr=subprocess.PIPE,
                                               text=True).strip()

            upstream.mkdir()
            git("init", "-b", "dev")
            git("config", "user.email", "ci-test@example.invalid")
            git("config", "user.name", "CI fixture")
            for name in ("early", "late"):
                directory = upstream / "components" / name
                (directory / "src").mkdir(parents=True)
                (directory / "Cargo.toml").write_text("[package]\n")
                (directory / "src/lib.rs").write_text("// baseline\n")
            git("add", ".")
            git("commit", "-m", "baseline")
            base = git("rev-parse", "HEAD")
            git("switch", "-c", "topic")
            for name in ("early", "late"):
                (upstream / "components" / name / "src/lib.rs").write_text("// changed\n")
                git("commit", "-am", name)
                if name == "early":
                    previous_push = git("rev-parse", "HEAD")
            head = git("rev-parse", "HEAD")

            fixture = root / "pulls.json"
            request = {"state": "open", "head": {"ref": "topic", "sha": head,
                       "repo": {"full_name": "owner/project"}},
                       "base": {"sha": base, "repo": {"full_name": "owner/project"}}}
            scenarios = [
                ("push", False, False, "dev", "0" * 40),
                ("push", False, False, "dev", previous_push),
                ("push", False, False, "unavailable", "0" * 40),
                ("push", True, False, "dev", previous_push),
                ("push", True, True, "dev", previous_push),
                ("pull_request", False, True, "dev", "0" * 40),
            ]
            for event, matched, preloaded, default, before in scenarios:
                with self.subTest(event=event, matched=matched, preloaded=preloaded,
                                  default=default, before=before):
                    if checkout.exists():
                        shutil.rmtree(checkout)
                    git("clone", "--depth=2", "--branch=topic", upstream.as_uri(), str(checkout),
                        cwd=root)
                    if preloaded:
                        git("fetch", "--no-tags", "--depth=1", "origin", base, cwd=checkout)
                    fixture.write_text(json.dumps([[request]] if matched else [[]]))
                    helper = checkout / "scripts/test/ci_push_base.py"
                    helper.parent.mkdir(parents=True)
                    shutil.copyfile(Path(__file__).with_name("ci_push_base.py"), helper)
                    output = root / "output"
                    output.unlink(missing_ok=True)
                    env = dict(os.environ, PATH=str(binaries) + os.pathsep + os.environ["PATH"],
                               EVENT_NAME=event, GIT_REF="refs/heads/topic", HEAD_SHA=head,
                               DEFAULT_BRANCH=default, GITHUB_REPOSITORY="owner/project",
                               GITHUB_REPOSITORY_OWNER="owner", PUSH_BEFORE_SHA=before,
                               PR_BASE_SHA=base if event == "pull_request" else "", SINCE_SHA="",
                               PR_FIXTURE=str(fixture), GITHUB_OUTPUT=str(output))
                    result = subprocess.run(["bash", "-c", script], cwd=checkout, env=env,
                                            text=True, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    since = output.read_text().removeprefix("since_ref=").strip()
                    if default == "unavailable":
                        self.assertEqual(since, "")
                        impact = ci_impact.analyze_pull_request(checkout, since)
                        self.assertTrue(impact.full, impact.reason)
                        continue
                    self.assertEqual(since, base)
                    paths = ci_impact.changed_paths_since(checkout, since)
                    names = ["early", "late", *ci_impact.OS_ROOT_PACKAGES.values(), "axtest"]
                    packages = [{"id": name, "name": name,
                                 "manifest_path": str(checkout / "components" / name / "Cargo.toml")}
                                for name in names]
                    metadata = {"packages": packages, "workspace_members": names,
                                "resolve": {"nodes": [{"id": name, "deps": []}
                                                      for name in names]}}
                    impact = ci_impact.analyze_changed_paths(
                        checkout, paths, {arch: metadata for arch in ci_impact.ARCH_TARGETS})
                    self.assertFalse(impact.full, impact.reason)
                    self.assertEqual(set(impact.changed_packages), {"early", "late"})
                    self.assertEqual(set(impact.affected_packages), {"early", "late"})


if __name__ == "__main__":
    unittest.main()
