#!/usr/bin/env python3

import os
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKSPACE_SCRIPT = ROOT / "scripts/test/ci_workspace.sh"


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
        # HEAD~49 is present in the depth-50 checkout. HEAD~50 is absent.
        cls.boundary = commits[1]
        cls.oldest = commits[0]
        cls.fork = fork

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

    def run_workspace(self, checkout, args, *, since="", artifact=False, fail=False):
        log = checkout / "calls.log"
        log.write_text("", encoding="utf-8")
        result = subprocess.run(
            ["bash", str(WORKSPACE_SCRIPT), *args],
            cwd=checkout,
            env={
                **self.git_env,
                "PATH": f"{checkout / 'bin'}{os.pathsep}{os.environ['PATH']}",
                "CALL_LOG": str(log),
                "SINCE_REF": since,
                "USE_XTASK_BIN": "true" if artifact else "false",
                "XTASK_STATUS": "17" if fail else "0",
            },
            capture_output=True,
            text=True,
        )
        calls = [
            shlex.split(line) for line in log.read_text(encoding="utf-8").splitlines()
        ]
        return result, calls

    def test_clippy_requires_a_verified_common_ancestor_in_the_checkout(self):
        for checkout, ref, expected, fallback in (
            (self.shallow, self.boundary, None, "unavailable"),
            (self.window, self.boundary, self.boundary, None),
            (self.window, self.oldest, None, "unavailable"),
            (self.branches, "origin/diverged", self.fork, None),
            (self.branches, "origin/unrelated", None, "common ancestor"),
            (self.window, "--help", None, "unavailable"),
            (self.window, "", None, "empty"),
        ):
            with self.subTest(checkout=checkout.name, ref=ref):
                result, calls = self.run_workspace(checkout, ["clippy"], since=ref)
                self.assertEqual(result.returncode, 0, result.stderr)
                expected_args = ["--since", expected] if expected else []
                self.assertEqual(calls, [["cargo", "xtask", "clippy", *expected_args]])
                if fallback:
                    self.assertIn(fallback, result.stderr)

    def test_std_gates_followups_on_incremental_base_and_propagates_failure(self):
        # Full run (no base) executes workspace tests and all follow-up checks.
        result, calls = self.run_workspace(self.window, ["std"], artifact=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls[0], ["tg-xtask", "test"])
        self.assertGreater(len(calls), 1)

        # Shallow fallback (unavailable base) also runs full tests and follow-ups.
        result, calls = self.run_workspace(
            self.shallow, ["std", self.boundary], artifact=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls[0], ["tg-xtask", "test"])
        self.assertGreater(len(calls), 1)

        # Incremental run with valid base skips untouched follow-ups.
        result, calls = self.run_workspace(
            self.window, ["std", self.boundary], artifact=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [["tg-xtask", "test", "--since", self.boundary]])

        # Failure stops immediately and propagates the non-zero exit code.
        result, calls = self.run_workspace(
            self.window, ["std", self.boundary], artifact=True, fail=True
        )
        self.assertEqual(result.returncode, 17, result.stderr)
        self.assertEqual(calls, [["tg-xtask", "test", "--since", self.boundary]])


if __name__ == "__main__":
    unittest.main()
