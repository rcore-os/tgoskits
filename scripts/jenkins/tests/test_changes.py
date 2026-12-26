"""Exercise command-only Jenkins checks against repository suite discovery."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "pipeline"))
import changes
import matrix
from ci_impact import CiImpact

ROOT = Path(__file__).resolve().parents[3]
ASUS = "test-suit/axvisor/board/asus-nuc15crh/linux/board-asus-nuc15crh-linux.toml"


class ChangesTest(unittest.TestCase):
    def setUp(self):
        self.board = dict(id="asus", name="ASUS", phase="axvisor", board=True,
                          command='cargo xtask axvisor test board --board asus-nuc15crh-linux --server "$OSTOOL_SERVER"')
        self.cpu = dict(id="cpu", name="CPU", phase="arceos",
                        command="cargo xtask arceos test qemu --arch aarch64 --test-group cpu")
        self.checks = [self.board, self.cpu, dict(id="other", phase="axvisor",
                       command="run-other", impact_targets=["axvisor:aarch64"])]

    def select(self, changed_paths=(), **fields):
        impact = CiImpact(False, "fixture", changed_paths, **fields)
        self.report = {}
        rows, _ = changes.select(ROOT, self.checks, impact, "base", self.report)
        return {row["id"]: row["command"] for row in rows}

    def test_command_only_and_mixed_changes(self):
        self.assertEqual(self.select(test_suite_paths=(ASUS,), exclusive=True),
                         {"asus": self.board["command"]})
        self.assertEqual(set(self.select(test_suite_paths=(ASUS,), affected_oses=("arceos",))),
                         {"asus", "cpu"})
        self.assertEqual(set(self.select(targets=("arceos:aarch64",))), {"cpu"})
        self.cpu["impact_targets"] = ["axvisor:x86_64"]
        self.assertEqual(set(self.select(targets=("axvisor:x86_64",))), {"cpu", "asus"})
        self.checks.extend([
            dict(id="wrapper", phase="static", command="check-board", impact_paths=["test-suit/axvisor"]),
            dict(id="unrelated", phase="static", command="check-all"),
        ])
        rows = self.select(changed_paths=(ASUS,), test_suite_paths=(ASUS,), exclusive=True)
        self.assertEqual(rows, {"asus": self.board["command"], "wrapper": "check-board"})

    def test_suite_only_narrows_a_matching_literal_qemu_command(self):
        standard = "test-suit/starryos/qemu/standard"
        config = f"{standard}/build-aarch64-unknown-none-softfloat.toml"
        plain = "cargo xtask starry test qemu --arch aarch64"
        check = dict(id="guest", name="Guest", phase="starry", command=plain,
                     suite=[dict(kind="starry-qemu", arch="aarch64")])
        self.checks.append(check)
        rows = self.select(test_suite_paths=(f"{standard}/pid1/qemu-aarch64.toml",), exclusive=True)
        self.assertEqual(list(rows.values()), [plain + " --test-case qemu/pid1"])

        for command in (plain + "\ncargo xtask ktest qemu -p starry-kernel --arch aarch64 --config " + config,
                        plain + " --extra-option keep"):
            with self.subTest(command=command):
                check["command"] = command
                rows = self.select(test_suite_paths=(config,), exclusive=True)
                self.assertEqual(rows, {"guest": command})

    def test_starry_suite_keeps_matching_kernel_check(self):
        self.checks = matrix.catalog("main")
        path = "test-suit/starryos/qemu/standard/pid1/qemu-aarch64.toml"
        rows = self.select(changed_paths=(path,), test_suite_paths=(path,), exclusive=True)
        self.assertEqual(len(rows), 3)
        self.assertIn("ci-config", rows)
        self.assertIn("cargo xtask starry test qemu --arch aarch64 --test-case qemu/pid1", rows.values())
        self.assertIn("starry-ktest-aarch64", rows)

    def test_registered_ktest_outside_suite_roots_keeps_its_owning_check(self):
        self.checks.append(dict(
            id="guest", name="Guest tests", phase="axvisor", command="run-guest",
            incremental_command="run-subset", impact_targets=["axvisor:loongarch64"],
            suite=[dict(kind="ktest-qemu", package="guest-tests", test="isolation", arch="loongarch64",
                        config="harness/build.toml", qemu_config="profiles/guest/qemu.toml")],
        ))
        for fields in (dict(changed_paths=("harness/tests/isolation.rs",)),
                       dict(changed_paths=("profiles/guest/qemu.toml",)),
                       dict(affected_packages=("guest-tests",))):
            with self.subTest(fields=fields):
                rows = self.select(targets=("arceos:aarch64",), **fields)
                self.assertEqual(rows, {"guest": "run-guest", "cpu": self.cpu["command"]})
        self.assertEqual(set(self.select(changed_paths=("harness-other/config.toml",),
                                         targets=("arceos:aarch64",))), {"cpu"})

    def test_fallback_scope(self):
        self.board["command"] = 'cargo xtask axvisor test board --board "$BOARD"'
        self.assertEqual(set(self.select(test_suite_paths=(ASUS,), exclusive=True)), {"asus", "other"})
        self.assertEqual(self.report["expanded_systems"], ["axvisor"])
        self.assertEqual(set(self.select(test_suite_paths=("unknown/test",), exclusive=True)),
                         {"asus", "other", "cpu"})
        self.assertEqual(self.report["strategy"], "full")
        self.assertIn("unknown/test", self.report["fallback"])

    def test_clippy_and_check_selection_use_verified_git_history(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        env = dict(PATH=os.environ["PATH"], GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "user.name=CI", "-c", "user.email=ci@example.invalid", *args],
                cwd=root, env=env, text=True,
            ).strip()

        git("init", "-q", "-b", "topic")
        git("commit", "-qm", "base", "--allow-empty")
        base = git("rev-parse", "HEAD")
        (root / "driver.rs").write_text("old change")
        git("add", "driver.rs")
        git("commit", "-qm", "old tip")
        previous = git("rev-parse", "HEAD")
        git("reset", "--hard", base)
        (root / "notes.md").write_text("replacement")
        git("add", "notes.md")
        git("commit", "-qm", "rewritten tip")

        with patch.object(matrix, "ROOT", ROOT):
            clippy = next(c for c in matrix.catalog("main") if c["id"] == "clippy")
        checks = [
            clippy,
            matrix.check_defaults(dict(id="lint", command="lint-all", incremental_command="lint-since"),
                                  "workspace/cargo", "workspace"),
            matrix.check_defaults(dict(id="driver", command="run-driver", impact_paths=["driver.rs"]),
                                  "workspace/cargo", "workspace"),
        ]

        def plan(event, since, branch="topic", verified=""):
            report = {}
            ref = f"refs/heads/{branch}" if event == "push" else ""
            inputs = dict(env, CI_EVENT=event, CI_REF=ref, SINCE_REF=since, CLIPPY_TREE_BASE=verified)
            with (
                patch.dict(os.environ, inputs, clear=True),
                patch.object(matrix, "ROOT", root),
                patch.object(matrix, "catalog", return_value=checks),
                patch.object(changes, "load_workspace_package_roots", return_value={}),
            ):
                rows = matrix.plan("main", report)
            return {(row["command"], row["since"]) for row in rows}, report

        def full_matrix(clippy_base):
            return {(clippy["command"], clippy_base), ("lint-all", ""), ("run-driver", "")}

        # A rewritten push must cover removed paths even if a merge base exists.
        for branch, since in (("topic", previous), ("dev", previous), ("topic", "f" * 40)):
            with self.subTest(branch=branch, push=since):
                result, report = plan("push", since, branch)
                self.assertEqual(result, full_matrix(""))
                self.assertEqual(report["strategy"], "full")
                self.assertTrue(report["fallback"])
        direct, report = plan("push", previous, verified=previous)
        self.assertEqual(direct, {('cargo xtask clippy --since-tree "$SINCE_REF" --fallback-full --jobs 4', previous),
                                  ("lint-all", ""), ("run-driver", "")})
        self.assertEqual(report["strategy"], "full")
        # An older verified baseline must never narrow the other checks.
        for candidate in (base, previous):
            result, report = plan("push", "", verified=candidate)
            self.assertEqual(result, {('cargo xtask clippy --since-tree "$SINCE_REF" --fallback-full --jobs 4',
                                       candidate), ("lint-all", ""), ("run-driver", "")})
            self.assertEqual(report["strategy"], "full")
        self.assertEqual(plan("push", "", verified="f" * 40)[0], full_matrix(""))
        self.assertEqual(plan("push", previous, verified=base)[0], full_matrix(""))
        for event, since in (("push", base), ("pull_request", previous)):
            with self.subTest(event=event):
                result, report = plan(event, since)
                self.assertEqual(result, {("lint-since", base), (clippy["command"], base)})
                self.assertEqual(report["strategy"], "incremental")
                self.assertEqual(report["changed_paths"], ("notes.md",))

        parent = git("rev-parse", "HEAD")
        (root / "jenkins").mkdir()
        (root / "jenkins/README.md").touch()
        git("add", "jenkins/README.md")
        git("commit", "-qm", "change a file under jenkins")
        # A full check matrix can still use a narrower package range for Clippy.
        for event, branch, since, expected in (
            ("workflow_dispatch", "", "", parent),
            ("workflow_dispatch", "", base, base),
            ("workflow_dispatch", "", "f" * 40, ""),
            ("schedule", "", "", parent),
            ("push", "dev", base, base),
            ("push", "main", base, base),
            ("push", "topic", "", ""),
            ("pull_request", "", previous, base),
        ):
            with self.subTest(event=event, branch=branch, since=since):
                result, report = plan(event, since, branch)
                self.assertEqual(result, full_matrix(expected))
                self.assertEqual(report["strategy"], "full")

        git("checkout", "-q", "--detach", base)
        self.assertEqual(plan("workflow_dispatch", "")[0], full_matrix(""))
