"""Exercise selection and report publication at the Jenkins catalog boundaries."""

from contextlib import chdir, redirect_stdout, redirect_stderr
from io import BytesIO, StringIO
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT / "scripts/jenkins/github"), str(ROOT / "scripts/jenkins/planning")]
import benchmark_docs
import local_ci
import matrix


class CatalogMigration(unittest.TestCase):
    def test_local_selection_preserves_board_and_schedule_boundaries(self):
        with chdir(ROOT), patch.object(matrix, "ROOT", ROOT), redirect_stderr(StringIO()):
            daily = local_ci.select(None, [], False)
            self.assertTrue(daily)
            boot = local_ci.select("boot", [], False)
            self.assertCountEqual([c["id"] for c in boot], [
                "someboot-artifacts", "axloader-qemu-x86-64", "axloader-qemu-aarch64",
                "axloader-qemu-riscv64", "axloader-qemu-loongarch64",
            ])
            self.assertEqual(boot, local_ci.select(None, ["boot.toml"], False))
            self.assertFalse(any(r.get("board") or r.get("scheduled") or r.get("benchmark")
                                 or r["manifest"].startswith(("apps/", "tests/benchmarks/")) for r in daily))
            checks = local_ci.select(None, ["test-suit/starryos/boards.toml"], True)
            self.assertTrue(checks and all(r["board"] for r in checks))
            with self.assertRaises(ValueError):
                local_ci.select(None, ["test-suit/starryos/boards.toml"], False)
            with self.assertRaises(ValueError):
                local_ci.select(None, ["arceos", "unknown.toml"], False)
            self.assertTrue(all(c.get("performance_report") for c in local_ci.select("benchmarks", [], False)))

    def test_external_matrix_excludes_private_resources(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(matrix, "ROOT", Path(tmp)):
            checks = Path("scripts/jenkins/checks")
            root = shutil.copytree(ROOT / checks, Path(tmp) / checks)
            (root / "common/new.toml").write_text(
                '[[check]]\nid="new-preflight"\nname="New"\ncommand="true"\n')
            plan = local_ci.hosted_matrix()
        self.assertIn("new-preflight", {row["id"] for row in plan["hosted"]})
        self.assertEqual({r["id"] for r in plan["hosted"] if r["image"] == "host"},
                         {"jenkins-tests", "ci-config"})
        rows = plan["portable"]
        ids = {row["id"] for row in rows}
        self.assertEqual(len(ids), len(rows))
        self.assertTrue({"clippy", "std-tests", "starry-qemu-riscv64"} <= ids)
        self.assertFalse(any("board" in key or "vmx" in key for key in ids))
        self.assertNotIn("arceos-qemu-cpu-x86-64", ids)
        self.assertNotIn("axloader-qemu-x86-64", ids)
        self.assertIn("lvz", next(r["image"] for r in rows if r["id"] == "axvisor-qemu-loongarch64"))

    def test_hosted_std_tests_use_the_pr_merge_base_or_fall_back_to_full(self):
        env = dict(PATH=os.environ["PATH"], GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "user.name=CI", "-c", "user.email=ci@example.invalid", *args],
                env=env, text=True,
            ).strip()

        def command(since):
            result = subprocess.run(
                [sys.executable, str(Path(local_ci.__file__).resolve()), "--hosted-check", "std-tests"],
                env=dict(env, SINCE_REF=since, PATH=f"{Path.cwd()}:{env['PATH']}"),
                capture_output=True, text=True, check=True)
            return result.stdout.splitlines()[-1]

        with tempfile.TemporaryDirectory() as tmp, chdir(tmp):
            checks = Path("scripts/jenkins/checks")
            shutil.copytree(ROOT / checks, checks)
            Path("cargo").write_text('#!/bin/sh\necho "$@"\n')
            Path("cargo").chmod(0o700)
            git("init", "-q")
            git("commit", "-qm", "root", "--allow-empty")
            fork = git("rev-parse", "HEAD")
            git("commit", "-qm", "base advanced", "--allow-empty")
            base = git("rev-parse", "HEAD")
            git("checkout", "-q", "--detach", fork)
            Path("README.md").write_text("docs")
            git("add", "README.md")
            git("commit", "-qm", "PR")
            self.assertEqual(command(base), f"xtask test --since {fork} --fallback-full")
            self.assertEqual(command("0"*40), "xtask test")
            self.assertEqual(command("f"*40), "xtask test")
            Path("Cargo.toml").write_text("[workspace]\n")
            git("add", "Cargo.toml")
            git("commit", "-qm", "workspace changed")
            self.assertEqual(command(base), "xtask test")

    def test_local_pipeline_keeps_settings_per_command(self):
        with patch.dict("os.environ", {"CARGO_BUILD_JOBS": "2"}, clear=True), redirect_stdout(StringIO()):
            configured = dict(id="configured", manifest="test", name="configured",
                              apk_region="local", apk_mirror="https://example.org", cargo_jobs=4,
                              command='test "$STARRY_APK_REGION $STARRY_APK_MIRROR $CARGO_BUILD_JOBS" = "local https://example.org 4"')
            plain = dict(id="plain", manifest="test", name="plain",
                         command='test "${STARRY_APK_REGION:-}${STARRY_APK_MIRROR:-}$CARGO_BUILD_JOBS" = 2')
            profiled = dict(plain, id="starry-qemu-aarch64", command='test "$CARGO_PROFILE_RELEASE_LTO" = thin')
            plain["command"] += ' && test -z "${CARGO_PROFILE_RELEASE_LTO+x}"'
            local_ci.run([plain, configured, profiled, plain], False)

    def test_local_pipeline_fails_fast(self):
        with tempfile.TemporaryDirectory() as tmp, chdir(tmp), redirect_stdout(StringIO()):
            first = dict(id="one", name="first", manifest="common/test",
                         command="touch started; false | true; touch continued")
            with self.assertRaisesRegex(RuntimeError, "one"):
                local_ci.run([first, dict(first, id="two", command="touch second")], False)
            self.assertTrue(Path("started").exists())
            self.assertFalse(Path("continued").exists() or Path("second").exists())

    def test_scheduled_publish_waits_for_this_runs_timer(self):
        client = Mock(root="/jenkins")
        now = 22 * 3600 + 900
        def timer(number, timestamp):
            return dict(number=number, timestamp=timestamp * 1000,
                        actions=[dict(causes=[dict(_class=benchmark_docs.TIMER)])])
        # Yesterday's build started late and is still less than 24 hours old.
        disabled = b"<flow-definition><properties/></flow-definition>"
        enabled = (b"<flow-definition><properties><job><triggers><hudson.triggers.TimerTrigger>"
                   b"<spec>40 5 * * *</spec></hudson.triggers.TimerTrigger></triggers></job>"
                   b"</properties></flow-definition>")
        self.assertFalse(benchmark_docs.timer_enabled(BytesIO(disabled)))
        self.assertTrue(benchmark_docs.timer_enabled(BytesIO(enabled)))
        stale = dict(builds=[timer(9, -3600)])
        with patch.object(benchmark_docs.time, "sleep") as sleep:
            client.request.side_effect = [stale, False]
            self.assertIsNone(benchmark_docs.scheduled_build(client, now, wait_seconds=30))
            sleep.assert_not_called()
        client.request.side_effect = [stale, True, dict(builds=[timer(10, now + 20)])]
        with patch.object(benchmark_docs.time, "sleep") as sleep:
            self.assertEqual(benchmark_docs.scheduled_build(client, now, wait_seconds=30), 10)
            sleep.assert_called_once_with(30)
            client.request.side_effect = [stale, benchmark_docs.Forbidden(), stale]
            self.assertIsNone(benchmark_docs.scheduled_build(client, now, wait_seconds=30))

    def test_docs_use_one_complete_scheduled_build(self):
        client = Mock(root="/jenkins")
        timer = dict(number=10, timestamp=3600000, actions=[dict(causes=[dict(_class=benchmark_docs.TIMER)])])
        client.request.return_value = dict(builds=[dict(number=11, actions=[]), timer])
        self.assertEqual(benchmark_docs.scheduled_build(client, 3601), 10)
        with self.assertRaises(ValueError):
            benchmark_docs.scheduled_build(client, 3600 + 86400)
        with chdir(ROOT), patch.object(matrix, "ROOT", ROOT), patch.dict("os.environ", {}, clear=True):
            rows = matrix.plan("benchmarks")
        identity = dict(PLAN_BUILD="10", PLAN_SHA="a" * 40, CI_EVENT="schedule")
        build = dict(building=False, result="SUCCESS", timestamp=3600000)
        metric = dict(name="example", value=2.5, unit="ms")
        reports = [[dict(metric, name=r["id"])] for r in rows if r["performance_report"]]
        for row, metrics in zip((r for r in rows if r["performance_report"]), reports, strict=True):
            if row["performance_source"] == "starry":
                metrics.append(dict(metric, name="linux/" + row["id"]))
        paired = next(i for i, values in enumerate(reports) if len(values) == 2)
        unpaired = reports.copy()
        unpaired[paired] = reports[paired][:1]
        mismatched = reports.copy()
        mismatched[paired] = [reports[paired][0], dict(reports[paired][1], unit="s")]
        for revision, state, inputs in [
            (identity, build, unpaired),
            (identity, build, mismatched),
            (identity, build, reports),
            (dict(identity, PLAN_BUILD="9"), build, reports),
            (dict(identity, CI_EVENT="workflow_dispatch"), build, reports),
            (identity, dict(build, result="UNSTABLE"), reports),
            (identity, build, [*reports[:-1], []]),
        ]:
            client.request.side_effect = [state, dict(identity=revision, rows=rows), *inputs]
            with tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp)
                if state != build or revision != identity or inputs != reports:
                    with self.assertRaises(ValueError):
                        benchmark_docs.export(client, 10, out)
                    self.assertFalse(list(out.iterdir()))
                    continue
                sha, day = benchmark_docs.export(client, 10, out)
                self.assertEqual((sha, str(day)), ("a" * 40, "1970-01-01"))
                self.assertEqual({p.stem for p in out.glob("*.json")}, {"arceos", "starry"})
                self.assertCountEqual([m for f in out.glob("*.json") for m in json.loads(f.read_text())],
                                      [m for r in reports for m in r])
