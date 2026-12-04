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

    def test_topic_history_covers_all_commits_or_conservatively_keeps_full(self):
        script = workflow_step_script("Resolve incremental base revision")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            upstream, checkout, binaries = [root / name for name in ("upstream", "checkout", "bin")]
            binaries.mkdir()
            (binaries / "gh").write_text(
                '#!/bin/sh\ncase "$*" in\n'
                '  *"/pulls"*) cat "$PR_FIXTURE" ;;\n'
                '  *"/compare/"*) [ "$COMPARE_OK" = 1 ] || exit 1; printf "%s\\n" "$COMPARE_BASE" ;;\n'
                '  *) exit 1 ;;\nesac\n'
            )
            (binaries / "gh").chmod(0o755)
            git_env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)

            def git(*args, cwd=upstream):
                return subprocess.check_output(["git", *args], cwd=cwd, env=git_env,
                                               stderr=subprocess.PIPE, text=True).strip()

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
            git("switch", "dev")
            (upstream / "upstream-only.txt").write_text("independent mainline change\n")
            git("add", ".")
            git("commit", "-m", "advance dev independently")
            advanced_base = git("rev-parse", "HEAD")
            request = {"state": "open", "head": {"ref": "topic", "sha": head,
                       "repo": {"full_name": "owner/project"}},
                       "base": {"sha": base, "repo": {"full_name": "owner/project"}}}
            fixture = root / "pulls.json"
            for depth, request_state, compare_ok, fetch_ok in (
                (3, "current", True, True),
                (3, "none", True, True),
                (2, "none", True, True),
                (3, "none", False, True),
                (3, "stale", True, True),
                (3, "advanced", True, True),
                (3, "advanced", True, False),
                (2, "advanced", True, True),
            ):
                with self.subTest(depth=depth, request_state=request_state, fetch_ok=fetch_ok):
                    if checkout.exists():
                        shutil.rmtree(checkout)
                    git("clone", f"--depth={depth}", "--branch=topic", upstream.as_uri(),
                        str(checkout), cwd=root)
                    shallow = (checkout / ".git/shallow").read_bytes()
                    (checkout / "scripts").mkdir()
                    (checkout / "scripts/test").symlink_to(
                        Path(__file__).resolve().parent, target_is_directory=True
                    )
                    record = copy.deepcopy(request)
                    if request_state == "stale":
                        record["head"]["sha"] = previous_push
                    elif request_state == "advanced":
                        record["base"]["sha"] = advanced_base
                        unavailable = subprocess.run(
                            ["git", "cat-file", "-e", advanced_base + "^{commit}"],
                            cwd=checkout, env=git_env, capture_output=True,
                        )
                        self.assertNotEqual(unavailable.returncode, 0)
                    if not fetch_ok:
                        git("remote", "set-url", "origin", str(root / "missing-upstream"),
                            cwd=checkout)
                    fixture.write_text(json.dumps([[]] if request_state == "none" else [[record]]))
                    output = root / "output"
                    trace = root / "git-trace.jsonl"
                    output.unlink(missing_ok=True)
                    trace.write_text("")
                    env = dict(git_env, PATH=str(binaries) + os.pathsep + os.environ["PATH"],
                               EVENT_NAME="push", GIT_REF="refs/heads/topic", HEAD_SHA=head,
                               DEFAULT_BRANCH="dev", GITHUB_REPOSITORY="owner/project",
                               GITHUB_REPOSITORY_OWNER="owner", PUSH_BEFORE_SHA=previous_push,
                               PR_BASE_SHA="", SINCE_SHA="", PR_FIXTURE=str(fixture),
                               COMPARE_OK="1" if compare_ok else "0", COMPARE_BASE=base,
                               CI_INCREMENTAL_FETCH_DEPTH="3", GIT_TRACE2_EVENT=str(trace),
                               GITHUB_OUTPUT=str(output))
                    result = subprocess.run(["bash", "-c", script], cwd=checkout, env=env,
                                            text=True, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    if not fetch_ok:
                        self.assertIn("fixed base fetch failed, exit 128", result.stderr)
                    since = output.read_text().removeprefix("since_ref=").strip()
                    full = (request_state == "stale" or
                            (request_state == "none" and (depth < 3 or not compare_ok)) or
                            (request_state == "advanced" and (depth < 3 or not fetch_ok)))
                    if full:
                        self.assertTrue(ci_impact.analyze_pull_request(checkout, since).full)
                        self.assertEqual(since, "")
                    else:
                        self.assertEqual(
                            {str(path) for path in ci_impact.changed_paths_since(checkout, since)},
                            {"components/early/src/lib.rs", "components/late/src/lib.rs"},
                        )
                    self.assertEqual(git("rev-parse", "HEAD", cwd=checkout), head)
                    fetches = [row["argv"] for line in trace.read_text().splitlines()
                               if (row := json.loads(line)).get("event") == "start"
                               and len(row.get("argv", [])) > 1 and row["argv"][1] == "fetch"]
                    self.assertEqual(len(fetches), int(request_state == "advanced"))
                    if fetches:
                        self.assertEqual(fetches[0][-2:], ["origin", advanced_base])
                    else:
                        self.assertEqual((checkout / ".git/shallow").read_bytes(), shallow)
                    if depth < 3:
                        self.assertIn(previous_push,
                                      (checkout / ".git/shallow").read_text().splitlines())


if __name__ == "__main__":
    unittest.main()
