#!/usr/bin/env python3

import copy
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest

from tools.ci.ci_push_base import select_base
from tools.ci import ci_impact

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
RESOLVE_SINCE_SCRIPT = WORKSPACE_ROOT / "tools/ci/ci_resolve_since.sh"


def parse_github_outputs(path: Path) -> dict[str, str]:
    outputs: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            outputs[key] = value
    return outputs


class PushBaseTests(unittest.TestCase):
    def test_only_current_same_repository_open_requests_supply_a_unique_base(self):
        repository = "owner/project"
        head, base = "a" * 40, "b" * 40
        request = {
            "state": "open",
            "head": {"ref": "topic", "sha": head, "repo": {"full_name": repository}},
            "base": {"sha": base, "repo": {"full_name": repository}},
        }
        self.assertEqual(
            select_base(
                [[request], [copy.deepcopy(request)]],
                repository,
                "refs/heads/topic",
                head,
            ),
            base,
        )
        for field, value in [
            ("state", "closed"),
            ("head.sha", "c" * 40),
            ("head.ref", "other"),
            ("head.repo.full_name", "other/project"),
            ("base.repo.full_name", "other/project"),
            ("base.sha", "invalid"),
        ]:
            with self.subTest(field=field):
                invalid = copy.deepcopy(request)
                target = invalid
                parts = field.split(".")
                for part in parts[:-1]:
                    target = target[part]
                target[parts[-1]] = value
                self.assertIsNone(
                    select_base([[invalid]], repository, "refs/heads/topic", head)
                )
        other = copy.deepcopy(request)
        other["base"]["sha"] = "d" * 40
        self.assertIsNone(
            select_base([[request, other]], repository, "refs/heads/topic", head)
        )
        for git_ref in ["refs/heads/main", "refs/heads/dev", "refs/tags/v1", ""]:
            self.assertIsNone(select_base([[request]], repository, git_ref, head))

    def test_event_base_selection_and_save_cache_without_fetching_history(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            git_log = root / "git.log"
            fake_git = root / "git"
            fake_git.write_text(
                "#!/bin/sh\n"
                'printf "%s\\n" "$*" >> "$GIT_LOG"\n'
                'if [ "$1" = "rev-parse" ]; then printf "parent-sha\\n"; exit 0; fi\n'
                "exit 1\n",
                encoding="utf-8",
            )
            fake_git.chmod(0o755)

            cases = [
                ("pull_request", "refs/pull/1/merge", "base-sha", "", "", "base-sha", "false"),
                ("push", "refs/heads/dev", "", "before-sha", "", "before-sha", "true"),
                ("push", "refs/heads/main", "", "0" * 40, "", "parent-sha", "true"),
                ("workflow_dispatch", "refs/heads/dev", "", "", "Ab" * 20, "ab" * 20, "false"),
                ("workflow_dispatch", "refs/heads/dev", "", "", "manual-sha", None, "false"),
                ("workflow_dispatch", "refs/heads/dev", "", "", "", "parent-sha", "false"),
            ]
            for (
                event_name,
                git_ref,
                pr_base,
                push_before,
                since_sha,
                expected_since,
                expected_cache,
            ) in cases:
                with self.subTest(event_name=event_name, git_ref=git_ref, since_sha=since_sha):
                    output = root / "output"
                    output.unlink(missing_ok=True)
                    git_log.unlink(missing_ok=True)
                    env = dict(
                        os.environ,
                        PATH=str(root) + os.pathsep + os.environ["PATH"],
                        GIT_LOG=str(git_log),
                        EVENT_NAME=event_name,
                        GIT_REF=git_ref,
                        HEAD_SHA="a" * 40,
                        DEFAULT_BRANCH="dev",
                        GITHUB_REPOSITORY="owner/project",
                        GITHUB_REPOSITORY_OWNER="owner",
                        PR_BASE_SHA=pr_base,
                        PUSH_BEFORE_SHA=push_before,
                        SINCE_SHA=since_sha,
                        GITHUB_OUTPUT=str(output),
                    )
                    result = subprocess.run(
                        ["bash", str(RESOLVE_SINCE_SCRIPT)],
                        cwd=WORKSPACE_ROOT,
                        env=env,
                        text=True,
                        capture_output=True,
                    )
                    if expected_since is None:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertFalse(output.exists())
                        continue
                    self.assertEqual(result.returncode, 0, result.stderr)
                    outputs = parse_github_outputs(output)
                    self.assertEqual(outputs["since_ref"], expected_since)
                    self.assertEqual(outputs["save_cache"], expected_cache)
                    if git_log.exists():
                        self.assertNotIn("fetch", git_log.read_text(encoding="utf-8"))

    def test_topic_history_covers_all_commits_or_conservatively_keeps_full(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            upstream, checkout, binaries = [
                root / name for name in ("upstream", "checkout", "bin")
            ]
            binaries.mkdir()
            (binaries / "gh").write_text(
                '#!/bin/sh\ncase "$*" in\n'
                '  *"/pulls"*) cat "$PR_FIXTURE" ;;\n'
                '  *"/compare/$COMPARE_TARGET...$HEAD_SHA"*) [ "$COMPARE_OK" = 1 ] || exit 1; printf "%s\\n" "$COMPARE_BASE" ;;\n'
                "  *) exit 1 ;;\nesac\n",
                encoding="utf-8",
            )
            (binaries / "gh").chmod(0o755)
            # The CI image has Python but no standalone jq, even when the host has it.
            (binaries / "jq").write_text("#!/bin/sh\nexit 127\n", encoding="utf-8")
            (binaries / "jq").chmod(0o755)

            def git(*args, cwd=upstream):
                return subprocess.check_output(
                    ["git", *args], cwd=cwd, stderr=subprocess.PIPE, text=True
                ).strip()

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
            git("commit", "--allow-empty", "-m", "advanced base")
            advanced = git("rev-parse", "HEAD")
            request = {
                "state": "open",
                "head": {
                    "ref": "topic",
                    "sha": head,
                    "repo": {"full_name": "owner/project"},
                },
                "base": {"sha": base, "repo": {"full_name": "owner/project"}},
            }
            fixture = root / "pulls.json"
            for depth, request_state, compare_ok, before in (
                (3, "current", False, previous_push),
                (2, "current", True, previous_push),
                (3, "advanced", True, previous_push),
                (2, "advanced", True, previous_push),
                (3, "ambiguous", True, previous_push),
                (3, "advanced", False, previous_push),
                (3, "none", True, "0" * 40),
                (2, "none", True, previous_push),
                (3, "none", False, previous_push),
                (3, "stale", True, previous_push),
            ):
                with self.subTest(
                    depth=depth, request_state=request_state, compare_ok=compare_ok
                ):
                    if checkout.exists():
                        shutil.rmtree(checkout)
                    git(
                        "clone",
                        f"--depth={depth}",
                        "--branch=topic",
                        upstream.as_uri(),
                        str(checkout),
                        cwd=root,
                    )
                    shallow = (checkout / ".git/shallow").read_bytes()
                    helper = checkout / "tools/ci/ci_push_base.py"
                    helper.parent.mkdir(parents=True)
                    shutil.copyfile(Path(__file__).with_name("ci_push_base.py"), helper)
                    record = copy.deepcopy(request)
                    if request_state == "ambiguous":
                        # Two independent merges share both parent commits as best bases.
                        git("fetch", "origin", "dev", cwd=checkout)
                        left = git("commit-tree", "HEAD^{tree}", "-p", head, "-p", advanced, "-m", "left")
                        right = git("commit-tree", "HEAD^{tree}", "-p", advanced, "-p", head, "-m", "right")
                        git("fetch", "origin", left, right, cwd=checkout)
                        git("checkout", "--detach", left, cwd=checkout)
                        record["head"]["sha"], record["base"]["sha"] = left, right
                        self.assertCountEqual(git("merge-base", "--all", "HEAD", right, cwd=checkout).splitlines(),
                                              [head, advanced])
                    if request_state == "advanced":
                        record["base"]["sha"] = advanced
                    if request_state == "stale":
                        record["head"]["sha"] = previous_push
                    fixture.write_text(
                        json.dumps([[]] if request_state == "none" else [[record]])
                    )
                    output = root / "output"
                    output.unlink(missing_ok=True)
                    env = dict(
                        os.environ,
                        PATH=str(binaries) + os.pathsep + os.environ["PATH"],
                        EVENT_NAME="push",
                        GIT_REF="refs/heads/topic",
                        HEAD_SHA=record["head"]["sha"] if request_state == "ambiguous" else head,
                        DEFAULT_BRANCH="dev",
                        GITHUB_REPOSITORY="owner/project",
                        GITHUB_REPOSITORY_OWNER="owner",
                        PUSH_BEFORE_SHA=before,
                        PR_BASE_SHA="",
                        SINCE_SHA="",
                        RUNNER_TEMP=str(root),
                        PR_FIXTURE=str(fixture),
                        COMPARE_OK="1" if compare_ok else "0",
                        COMPARE_TARGET="dev" if request_state == "none" else record["base"]["sha"],
                        COMPARE_BASE=head if request_state == "ambiguous" else base,
                        GITHUB_OUTPUT=str(output),
                    )
                    result = subprocess.run(
                        ["bash", str(RESOLVE_SINCE_SCRIPT)],
                        cwd=checkout,
                        env=env,
                        text=True,
                        capture_output=True,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual((checkout / ".git/shallow").read_bytes(), shallow)
                    outputs = parse_github_outputs(output)
                    self.assertEqual(outputs["save_cache"], "false")
                    since = outputs["since_ref"]
                    if request_state in ("stale", "ambiguous") or (request_state == "advanced" and not compare_ok) or (
                        depth < 3 or (request_state == "none" and not compare_ok)
                    ):
                        self.assertEqual(since, "")
                        impact = ci_impact.analyze_pull_request(checkout, since)
                        self.assertTrue(impact.full, impact.reason)
                    else:
                        self.assertEqual(since, base)
                        self.assertEqual(
                            {
                                str(path)
                                for path in ci_impact.changed_paths_since(checkout, since)
                            },
                            {"components/early/src/lib.rs", "components/late/src/lib.rs"},
                        )


if __name__ == "__main__":
    unittest.main()
