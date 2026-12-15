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


    def test_topic_history_covers_all_commits_or_conservatively_keeps_full(self):
        script = workflow_step_script("Resolve incremental base revision")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            upstream, checkout, binaries = [root / name for name in ("upstream", "checkout", "bin")]
            binaries.mkdir()
            (binaries / "gh").write_text(
                '#!/bin/sh\ncase "$*" in\n'
                '  *"/pulls"*) cat "$PR_FIXTURE" ;;\n'
                '  *"/compare/"*) [ "$COMPARE_OK" = 1 ] || exit 1; printf \'{"merge_base_commit":{"sha":"%s"}}\\n\' "$COMPARE_BASE" ;;\n'
                '  *) exit 1 ;;\nesac\n'
            )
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
            request = {"state": "open", "head": {"ref": "topic", "sha": head,
                       "repo": {"full_name": "owner/project"}},
                       "base": {"sha": base, "repo": {"full_name": "owner/project"}}}
            fixture = root / "pulls.json"
            for depth, request_state, compare_ok, before in (
                (3, "current", True, previous_push),
                (3, "none", True, "0" * 40),
                (2, "none", True, previous_push),
                (3, "none", False, previous_push),
                (3, "stale", True, previous_push),
            ):
                with self.subTest(depth=depth, request_state=request_state, compare_ok=compare_ok):
                    if checkout.exists():
                        shutil.rmtree(checkout)
                    git("clone", f"--depth={depth}", "--branch=topic", upstream.as_uri(),
                        str(checkout), cwd=root)
                    shallow = (checkout / ".git/shallow").read_bytes()
                    helper_dir = checkout / "scripts/test"
                    helper_dir.mkdir(parents=True)
                    for name in ("ci_push_base.py", "ci_workflow_gate.py"):
                        shutil.copyfile(Path(__file__).with_name(name), helper_dir / name)
                    record = copy.deepcopy(request)
                    if request_state == "stale":
                        record["head"]["sha"] = previous_push
                    fixture.write_text(json.dumps([[]] if request_state == "none" else [[record]]))
                    output = root / "output"
                    output.unlink(missing_ok=True)
                    env = dict(os.environ, PATH=str(binaries) + os.pathsep + os.environ["PATH"],
                               EVENT_NAME="push", GIT_REF="refs/heads/topic", HEAD_SHA=head,
                               DEFAULT_BRANCH="dev", GITHUB_REPOSITORY="owner/project",
                               GITHUB_REPOSITORY_OWNER="owner", PUSH_BEFORE_SHA=before,
                               PR_BASE_SHA="", SINCE_SHA="", PR_FIXTURE=str(fixture),
                               COMPARE_OK="1" if compare_ok else "0", COMPARE_BASE=base,
                               GITHUB_OUTPUT=str(output))
                    result = subprocess.run(["bash", "-c", script], cwd=checkout, env=env,
                                            text=True, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual((checkout / ".git/shallow").read_bytes(), shallow)
                    since = output.read_text().removeprefix("since_ref=").strip()
                    if request_state == "stale" or (request_state == "none" and (depth < 3 or not compare_ok)):
                        self.assertEqual(since, "")
                        impact = ci_impact.analyze_pull_request(checkout, since)
                        self.assertTrue(impact.full, impact.reason)
                    else:
                        self.assertEqual(since, base)
                        self.assertEqual(
                            {str(path) for path in ci_impact.changed_paths_since(checkout, since)},
                            {"components/early/src/lib.rs", "components/late/src/lib.rs"},
                        )


if __name__ == "__main__":
    unittest.main()
