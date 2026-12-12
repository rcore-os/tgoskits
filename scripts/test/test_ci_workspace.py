#!/usr/bin/env python3

import json
import os
import shlex
import shutil
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class WorkspaceCommandTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temporary = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temporary.cleanup)
        cls.root = Path(temporary.name)
        source = cls.root / "source"
        source.mkdir()
        cls.git_env = {
            **os.environ,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "CI fixture",
            "GIT_AUTHOR_EMAIL": "ci@example.invalid",
            "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z",
            "GIT_COMMITTER_NAME": "CI fixture",
            "GIT_COMMITTER_EMAIL": "ci@example.invalid",
            "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z",
        }
        cls.git(source, "init", "-q", "-b", "main")
        tree = cls.git(source, "mktree", input="")
        commits = [cls.git(source, "commit-tree", tree, "-m", "root")]
        for index in range(50):
            commits.append(
                cls.git(
                    source, "commit-tree", tree, "-p", commits[-1], "-m", f"step {index}"
                )
            )
        cls.git(source, "update-ref", "refs/heads/main", commits[-1])
        fork = commits[-4]
        divergent = cls.git(source, "commit-tree", tree, "-p", fork, "-m", "diverged")
        unrelated = cls.git(source, "commit-tree", tree, "-m", "unrelated root")
        cls.git(source, "update-ref", "refs/heads/diverged", divergent)
        cls.git(source, "update-ref", "refs/heads/unrelated", unrelated)
        advanced = cls.git(source, "commit-tree", tree, "-p", fork, "-m", "advanced dev")
        cls.git(source, "update-ref", "refs/heads/advanced", advanced)
        cls.advanced = advanced
        # HEAD~49 is present in the depth-50 checkout. HEAD~50 is absent.
        cls.boundary = commits[1]
        cls.oldest = commits[0]
        cls.fork = fork

        cls.commands = {
            check["id"]: check
            for check in tomllib.loads(
                (ROOT / ".github/ci/checks/workspace.toml").read_text(encoding="utf-8")
            )["check"]
        }
        cls.shallow = cls.checkout(source, "shallow", "--depth=1")
        cls.window = cls.checkout(source, "window", "--depth=50")
        cls.branches = cls.checkout(
            source, "branches", "--depth=50", "--no-single-branch"
        )

    @classmethod
    def git(cls, cwd, *args, **kwargs):
        return subprocess.run(
            ["git", *args],
            cwd=cwd,
            env=cls.git_env,
            check=True,
            capture_output=True,
            text=True,
            **kwargs,
        ).stdout.strip()

    @classmethod
    def checkout(cls, source, name, *options):
        checkout = cls.root / name
        cls.git(cls.root, "clone", "-q", *options, source.as_uri(), name)
        (checkout / "scripts").mkdir()
        (checkout / "scripts/test").symlink_to(ROOT / "scripts/test", target_is_directory=True)
        for path, content in {
            "bin/cargo": (
                'printf "cargo %s\\n" "$*" >> "$CALL_LOG"\n'
                'exit "${XTASK_STATUS:-0}"'
            ),
            "target/debug/tg-xtask": (
                'printf "tg-xtask %s\\n" "$*" >> "$CALL_LOG"\n'
                'exit "${XTASK_STATUS:-0}"'
            ),
            "bin/sfdisk": ":",
            "apps/starry/linux-perf/test-download.sh": 'echo linux-perf >> "$CALL_LOG"',
        }.items():
            stub = checkout / path
            stub.parent.mkdir(parents=True, exist_ok=True)
            stub.write_text(f"#!/bin/bash\n{content}\n", encoding="utf-8")
            stub.chmod(0o755)
        qperf = checkout / "tools/qperf/tests/prebuild.py"
        qperf.parent.mkdir(parents=True)
        qperf.write_text(
            'import os\nwith open(os.environ["CALL_LOG"], "a") as log:\n'
            '    print("qperf prebuild", file=log)\n',
            encoding="utf-8",
        )
        return checkout

    def run_check(
        self, checkout, check_id, since, *, artifact=False, override=False, fail=False,
        fetch_depth="50",
    ):
        check = self.commands[check_id]
        command = check["pull_request_command" if override else "command"]
        temporary = tempfile.TemporaryDirectory(dir=self.root)
        self.addCleanup(temporary.cleanup)
        isolated = Path(temporary.name) / "checkout"
        shutil.copytree(checkout, isolated, symlinks=True)
        checkout = isolated
        head = self.git(checkout, "rev-parse", "HEAD")
        log = checkout / "calls.log"
        trace = checkout / "git-trace.jsonl"
        log.write_text("", encoding="utf-8")
        trace.write_text("", encoding="utf-8")
        environment = {
            **self.git_env,
            "PATH": f"{checkout / 'bin'}{os.pathsep}{os.environ['PATH']}",
            "CALL_LOG": str(log),
            "SINCE_REF": since,
            "GIT_TRACE2_EVENT": str(trace),
            "USE_XTASK_BIN": "true" if artifact else "false",
            "XTASK_STATUS": "17" if fail else "0",
        }
        if fetch_depth is None:
            environment.pop("CI_INCREMENTAL_FETCH_DEPTH", None)
        else:
            environment["CI_INCREMENTAL_FETCH_DEPTH"] = fetch_depth
        result = subprocess.run(
            ["bash", "-e", "-o", "pipefail", "-c", command],
            cwd=checkout,
            env=environment,
            capture_output=True,
            text=True,
        )
        calls = [
            shlex.split(line) for line in log.read_text(encoding="utf-8").splitlines()
        ]
        self.assertEqual(self.git(checkout, "rev-parse", "HEAD"), head)
        fetches = [
            row["argv"] for line in trace.read_text().splitlines()
            if (row := json.loads(line)).get("event") == "start"
            and len(row.get("argv", [])) > 1 and row["argv"][1] == "fetch"
        ]
        return result, calls, fetches

    def test_clippy_requires_a_verified_common_ancestor_in_the_checkout(self):
        for checkout, ref, expected, fallback, fetch_count, fetch_depth in (
            (self.shallow, self.boundary, None, "unavailable", 1, "50"),
            (self.window, self.boundary, self.boundary, None, 0, "50"),
            (self.window, self.oldest, None, "unavailable", 1, "50"),
            (self.branches, "origin/diverged", self.fork, None, 0, "50"),
            (self.branches, "origin/unrelated", None, "common ancestor", 0, "50"),
            (self.window, "--help", None, "unavailable", 0, "50"),
            (self.window, "origin/missing", None, "unavailable", 0, "50"),
            (self.window, "", None, "empty", 0, "50"),
            (self.window, self.advanced, self.fork, None, 1, "50"),
            (self.window, self.boundary, self.boundary, None, 0, "0"),
            (self.window, self.boundary, self.boundary, None, 0, None),
            (self.window, self.advanced, None, "unavailable", 0, "0"),
            (self.window, self.advanced, None, "unavailable", 0, None),
        ):
            with self.subTest(checkout=checkout.name, ref=ref, depth=fetch_depth):
                result, calls, fetches = self.run_check(
                    checkout, "run-clippy", ref, fetch_depth=fetch_depth
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                expected_args = ["--since", expected] if expected else []
                self.assertEqual(calls, [["cargo", "xtask", "clippy", *expected_args]])
                if fallback:
                    self.assertIn(fallback, result.stderr)
                self.assertEqual(len(fetches), fetch_count)
                if fetches:
                    self.assertEqual(fetches[0][-2:], ["origin", ref])

    def test_std_applies_only_the_explicit_base_and_preserves_followup_checks(self):
        for checkout, override, fail, expected in (
            (self.window, True, False, ["--since", self.boundary]),
            (self.shallow, True, False, []),
            (self.window, False, False, []),
            (self.window, True, True, ["--since", self.boundary]),
        ):
            with self.subTest(checkout=checkout.name, override=override, fail=fail):
                result, calls, _ = self.run_check(
                    checkout,
                    "test-with-std",
                    self.boundary,
                    artifact=True,
                    override=override,
                    fail=fail,
                )
                self.assertEqual(result.returncode, 17 if fail else 0, result.stderr)
                expected_calls = [["tg-xtask", "test", *expected]]
                if not fail:
                    expected_calls.extend([
                        ["linux-perf"],
                        [
                            "tg-xtask", "cross-test", "--arch", "aarch64", "-p",
                            "task-switch", "--no-default-features",
                        ],
                        ["cargo", "test", "-p", "qperf", "--test", "reg"],
                        ["qperf", "prebuild"],
                    ])
                self.assertEqual(calls, expected_calls)
