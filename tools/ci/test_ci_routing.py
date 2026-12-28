#!/usr/bin/env python3

import json
import os
import re
import runpy
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path

from tools.ci.check_ci_routing import (
    check_mirrored_payload_consistency,
    list_items_in_order,
    mapping_block,
    named_step_block,
)
WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
CI_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/ci.yml"
STARRY_APPS_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/starry-apps.yml"
AXVISOR_NIGHTLY_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/axvisor-nightly.yml"
BENCHMARKS_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/benchmarks.yml"
REUSABLE_CHECK_MATRIX = (
    WORKSPACE_ROOT / ".github/workflows/reusable-check-matrix.yml"
)


class MirroredPayloadTests(unittest.TestCase):
    def test_shared_payload_discovery_does_not_need_case_names(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            smoke = root / "apps/starry/generated-case"
            benchmark = root / "tests/benchmarks/starry/generated-case"
            smoke.mkdir(parents=True)
            benchmark.mkdir(parents=True)
            (smoke / "payload.sh").write_text("same\n", encoding="utf-8")
            (benchmark / "payload.sh").write_text("same\n", encoding="utf-8")
            # Even byte-identical copies can drift. The benchmark owns the file.
            self.assertTrue(check_mirrored_payload_consistency(root))
            (smoke / "payload.sh").unlink()
            (smoke / "payload.sh").symlink_to(os.path.relpath(benchmark / "payload.sh", smoke))
            self.assertEqual(check_mirrored_payload_consistency(root), [])
            (benchmark / "payload.sh").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("generated-case/payload.sh", errors[0])

            (benchmark / "payload.sh").write_text("changed\n", encoding="utf-8")
            (smoke / "payload.sh").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("missing mirrored benchmark payload file", errors[0])

    def test_shared_build_configuration_must_remain_consistent(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            smoke = root / "apps/starry/generated-case"
            benchmark = root / "tests/benchmarks/starry/generated-case"
            smoke.mkdir(parents=True)
            benchmark.mkdir(parents=True)
            build = "build-x86_64-unknown-none.toml"
            (smoke / build).symlink_to(os.path.relpath(benchmark / build, smoke))
            (benchmark / "build-x86_64-unknown-none.toml").write_text(
                "features = []\n", encoding="utf-8"
            )
            (smoke / "qemu-x86_64.toml").write_text("{}\n", encoding="utf-8")
            (benchmark / "qemu-x86_64-benchmark.toml").write_text(
                "{}\n", encoding="utf-8"
            )

            self.assertEqual(check_mirrored_payload_consistency(root), [])
            (smoke / build).unlink()
            (smoke / build).write_text(
                "features = ['changed']\n", encoding="utf-8"
            )
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("build-x86_64-unknown-none.toml", errors[0])
            (benchmark / "build-x86_64-unknown-none.toml").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("missing mirrored benchmark payload file", errors[0])


class RunnerTrustTests(unittest.TestCase):
    def test_container_workspace_persists_exact_checkout_trust_for_later_git(
        self,
    ) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        prep_script = workflow_step_script_in(workflow, "Prepare container workspace")
        command_script = workflow_step_script_in(workflow, "Run command")
        self.assertTrue(prep_script)
        self.assertTrue(command_script)

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            checkout = root / "checkout"
            unrelated = root / "unrelated"
            home = root / "home"
            runner_temp = root / "runner-temp"
            checkout.mkdir()
            unrelated.mkdir()
            home.mkdir()
            runner_temp.mkdir()

            env = os.environ.copy()
            for name in tuple(env):
                if name.startswith(
                    (
                        "GIT_CONFIG_",
                        "GIT_TEST_ASSUME_DIFFERENT_OWNER",
                        "XDG_CONFIG_HOME",
                    )
                ):
                    env.pop(name)
            env.update(
                {
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "HOME": str(home),
                }
            )

            subprocess.run(
                ["git", "init", "--quiet", str(checkout)],
                env=env,
                check=True,
            )
            subprocess.run(
                ["git", "init", "--quiet", str(unrelated)],
                env=env,
                check=True,
            )
            (checkout / "tracked.txt").write_text("tracked\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(checkout), "add", "tracked.txt"],
                env=env,
                check=True,
            )

            env.update(
                {
                    "GITHUB_WORKSPACE": str(checkout),
                    "GIT_TEST_ASSUME_DIFFERENT_OWNER": "1",
                    "PERFORMANCE_REPORT": "false",
                    "REUSABLE_COMMAND": (
                        "git ls-files --cached --others --exclude-standard"
                    ),
                    "RUNNER_TEMP": str(runner_temp),
                    "TGOSKITS_PREBUILT_CONTAINER": "1",
                    "USE_XTASK_BIN": "false",
                    "WIFI_SECRETS": "false",
                }
            )

            untrusted = subprocess.run(
                ["git", "ls-files", "--cached", "--others", "--exclude-standard"],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                untrusted.returncode,
                128,
                "fixture did not trigger different-owner protection:\n"
                f"{untrusted.stderr}",
            )

            prep = subprocess.run(
                ["bash", "-e", "-c", prep_script],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                prep.returncode,
                0,
                f"container workspace prep failed:\n{prep.stderr}",
            )

            command = subprocess.run(
                ["bash", "-e", "-c", command_script],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                command.returncode,
                0,
                f"later Run command lost checkout trust:\n{command.stderr}",
            )
            self.assertEqual(command.stdout.splitlines(), ["tracked.txt"])

            unrelated_result = subprocess.run(
                ["git", "rev-parse", "--is-inside-work-tree"],
                cwd=unrelated,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                unrelated_result.returncode,
                128,
                "container workspace prep must not trust repositories other than "
                "GITHUB_WORKSPACE",
            )

    def test_run_command_xtask_shim_rewrites_multiline_and_passes_cargo_through(
        self,
    ) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        command_script = workflow_step_script_in(workflow, "Run command")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / "workspace"
            runner_temp = root / "runner-temp"
            bin_dir = root / "bin"
            (workspace / "target/debug").mkdir(parents=True)
            runner_temp.mkdir()
            bin_dir.mkdir()

            xtask_bin = workspace / "target/debug/tg-xtask"
            xtask_bin.write_text('#!/bin/sh\nprintf "XTASK:%s\\n" "$*"\n', encoding="utf-8")
            xtask_bin.chmod(0o755)

            real_cargo = bin_dir / "cargo"
            real_cargo.write_text('#!/bin/sh\nprintf "CARGO:%s\\n" "$*"\n', encoding="utf-8")
            real_cargo.chmod(0o755)

            env = os.environ.copy()
            env.update(
                {
                    "GITHUB_WORKSPACE": str(workspace),
                    "PATH": f"{bin_dir}{os.pathsep}{env['PATH']}",
                    "PERFORMANCE_REPORT": "false",
                    "REUSABLE_COMMAND": (
                        "cargo xtask first --flag\n"
                        "cargo metadata --no-deps\n"
                        "cargo xtask second\n"
                        'printf "ENV:%s\\n" "$XTASK_BIN"'
                    ),
                    "RUNNER_TEMP": str(runner_temp),
                    "USE_XTASK_BIN": "true",
                    "WIFI_SECRETS": "false",
                }
            )
            result = subprocess.run(
                ["bash", "-e", "-o", "pipefail", "-c", command_script],
                cwd=workspace,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                result.stdout.splitlines(),
                [
                    "XTASK:first --flag",
                    "CARGO:metadata --no-deps",
                    "XTASK:second",
                    f"ENV:{xtask_bin}",
                ],
            )

    def test_comparison_groups_commands_and_propagates_failures(self) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        script = workflow_step_script_in(workflow, "Run command")
        commands = [
            f"cargo xtask benchmark --os {os_name} --test uvc" for os_name in ("linux", "starry")
        ]
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            cargo = root / "cargo"
            cargo.write_text(
                """#!/bin/bash
set -eu
if [[ "$4" == linux ]]; then
  test ! -s "$TG_BENCH_BOARD_ID_FILE"
  echo board-1 > "$TG_BENCH_BOARD_ID_FILE"
else
  test "$(cat "$TG_BENCH_BOARD_ID_FILE")" = board-1
fi
printf 'output=%s' "$4"
if [[ "$4" == "$FAIL_OS" ]]; then exit 42; fi
""",
                encoding="utf-8",
            )
            cargo.chmod(0o755)
            for failure in ("linux", "starry", ""):
                with self.subTest(failure=failure):
                    result = subprocess.run(
                        ["bash", "-c", script],
                        env=dict(
                            os.environ,
                            PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                            RUNNER_TEMP=temporary,
                            STARRY_COMPARISON="true",
                            PERFORMANCE_REPORT="true",
                            REUSABLE_COMMAND="\n".join(commands),
                            FAIL_OS=failure,
                            USE_XTASK_BIN="false",
                            STARRY_QEMU="false",
                            PREPARED_IMAGE="",
                        ),
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(result.returncode, 42 if failure else 0, result)
                    log = (root / "reusable-command.log").read_text(encoding="utf-8")
                    expected = commands[:1] if failure == "linux" else commands
                    self.assertEqual(
                        [line for line in log.splitlines() if line.startswith("::group::")],
                        [f"::group::{command}" for command in expected],
                    )
                    for command in expected:
                        self.assertIn(
                            f"::group::{command}\noutput={command.split()[4]}\n::endgroup::", log
                        )
                    self.assertFalse(list(root.glob("bench-board.*")))


class NightlyResultPropagationTests(unittest.TestCase):
    def _result_scripts(self) -> dict[str, str]:
        # Verify each caller's with: mapping, then execute the actual shell body
        # from the composite action so its inputs and failure propagation stay
        # coupled to the implementation under test.
        action = (
            WORKSPACE_ROOT / ".github/actions/ci-result/action.yml"
        ).read_text(encoding="utf-8")
        action_step = named_step_block(action, "Render result")
        run_lines = action_step.splitlines()
        run_index = next(
            index for index, line in enumerate(run_lines) if line.strip() == "run: |"
        )
        action_script = textwrap.dedent("\n".join(run_lines[run_index + 1 :]))
        scripts = {}
        expected = (
            (
                "starry-apps",
                STARRY_APPS_WORKFLOW,
                ("Plan=${{ needs.plan.result }}", "Apps=${{ needs.checks.result }}"),
                ("Plan", "Apps"),
            ),
            (
                "axvisor-nightly",
                AXVISOR_NIGHTLY_WORKFLOW,
                ("Plan=${{ needs.plan.result }}", "Checks=${{ needs.checks.result }}"),
                ("Plan", "Checks"),
            ),
        )
        for label, workflow_path, stages, required in expected:
            workflow = workflow_path.read_text(encoding="utf-8")
            result_step = named_step_block(workflow, "Report result")
            self.assertIn("uses: ./.github/actions/ci-result", result_step)
            inputs = mapping_block(result_step, "with", 8)
            for stage in stages:
                self.assertIn(stage, inputs)
            for required_stage in required:
                self.assertIn(f"            {required_stage}", inputs)
            scripts[label] = (
                f"export STAGES=\"$(printf 'Plan=%s\\n{required[1]}=%s' "
                '"$PLAN_RESULT" "$CHECKS_RESULT")"\n'
                f"export REQUIRED_STAGES=\"$(printf 'Plan\\n{required[1]}')\"\n"
                + action_script
            )
        return scripts

    def test_result_jobs_propagate_a_failed_plan(self) -> None:
        for label, script in self._result_scripts().items():
            with self.subTest(workflow=label):
                completed = run_result_summary_step(
                    script, PLAN_RESULT="failure"
                )
                self.assertNotEqual(completed.returncode, 0)

    def test_result_jobs_propagate_failed_checks(self) -> None:
        for label, script in self._result_scripts().items():
            with self.subTest(workflow=label):
                completed = run_result_summary_step(
                    script, CHECKS_RESULT="failure"
                )
                self.assertNotEqual(completed.returncode, 0)

    def test_result_jobs_succeed_when_every_stage_passes(self) -> None:
        for label, script in self._result_scripts().items():
            with self.subTest(workflow=label):
                completed = run_result_summary_step(script)
                self.assertEqual(completed.returncode, 0)


class BenchmarkProducerGateTests(unittest.TestCase):
    """Every benchmark matrix reports its results and gates history updates."""

    # job id -> (result stage title, performance report artifact prefix)
    EXPECTED_PRODUCERS = {
        "arceos_performance": ("ArceOS performance", "arceos-nightly-performance"),
        "axvisor_performance": ("AxVisor performance", "axvisor-nightly-performance"),
        "starry_performance": ("Starry performance", "starry-apps-nightly-performance"),
        "starry_board_performance": (
            "Starry board performance",
            "starry-apps-nightly-performance",
        ),
    }

    def _jobs(self) -> str:
        return mapping_block(
            BENCHMARKS_WORKFLOW.read_text(encoding="utf-8"),
            "jobs",
            0,
        )

    def test_benchmark_jobs_are_performance_matrix_producers(self) -> None:
        jobs = self._jobs()
        job_ids = re.findall(r"^  ([a-z0-9_-]+):$", jobs, re.M)
        performance_jobs = {
            job_id
            for job_id in job_ids
            if re.search(
                r"matrix_json: \$\{\{ needs\.plan\.outputs\.[a-z0-9_-]*performance_matrix \}\}",
                mapping_block(jobs, job_id, 2),
            )
        }
        self.assertEqual(frozenset(self.EXPECTED_PRODUCERS), performance_jobs)
        for job_id in sorted(self.EXPECTED_PRODUCERS):
            with self.subTest(job_id=job_id):
                job = mapping_block(jobs, job_id, 2)
                self.assertIn("uses: ./.github/workflows/reusable-check-matrix.yml", job)
                self.assertIn(
                    f"matrix_json: ${{{{ needs.plan.outputs.{job_id}_matrix }}}}",
                    job,
                )
                self.assertIn("fail_fast: false", job)

    def test_benchmark_producers_report_and_gate_history(self) -> None:
        jobs = self._jobs()
        result_job = mapping_block(jobs, "result", 2)
        self.assertTrue(result_job)
        result_needs = set(list_items_in_order(result_job, "needs", 4))

        benchmark_updates = mapping_block(jobs, "benchmark-updates", 2)
        self.assertTrue(benchmark_updates)
        update_needs = set(list_items_in_order(benchmark_updates, "needs", 4))
        benchmark_updates_condition = mapping_block(
            benchmark_updates.replace("if: >-", "if:"),
            "if",
            4,
        )

        for job_id, (stage, artifact_prefix) in sorted(self.EXPECTED_PRODUCERS.items()):
            with self.subTest(job_id=job_id):
                self.assertIn(job_id, result_needs)
                self.assertIn(f"pattern: {artifact_prefix}-*", result_job)
                self.assertIn(
                    f"{stage}=${{{{ needs.{job_id}.result }}}}",
                    result_job,
                )
                self.assertIn(f"            {stage}", result_job)
                self.assertIn(job_id, update_needs)
                self.assertIn(
                    f"needs.{job_id}.result == 'success'",
                    benchmark_updates_condition,
                )
                self.assertIn(artifact_prefix, benchmark_updates)


class CommandEnvironmentRoutingTests(unittest.TestCase):
    def test_matrix_environment_preserves_runner_defaults_and_explicit_overrides(self) -> None:
        import ci_plan

        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        step = named_step_block(workflow, "Run command")
        script = workflow_step_script_in(workflow, "Run command")
        bindings = re.findall(
            r"^\s+([A-Z_]+): \$\{\{ matrix\.([a-z_]+) \}\}$", step, re.M
        )
        mirror_vars = (
            "STARRY_APK_MIRROR", "ALPINE_CDN", "ALPINE_MIRROR",
            "DNSMASQ_APK_MIRROR", "DROPBEAR_APK_MIRROR",
            "STARRYWRT_APK_MIRROR", "VISUAL_ALPINE_MIRROR",
        )
        tracked = ("STARRY_APK_REGION", *mirror_vars)
        command = "printf '%s\\n' " + " ".join(
            f'"${{{name}:-}}"' for name in tracked
        ) + ' "${STARRY_WIFI_SSID+set}" "${STARRY_WIFI_PASSWORD+set}"'
        runner = {name: "https://runner.example.test/alpine" for name in mirror_vars}
        runner.update(
            STARRY_APK_REGION="local", ALPINE_CDN="https://cdn.example.test/alpine"
        )
        explicit_mirror = "https://task.example.test/alpine"
        custom_mirrors = {name: explicit_mirror for name in mirror_vars}
        scenarios = (
            ("unconfigured", {}, {}, {"STARRY_APK_REGION": "china"}),
            ("runner defaults", {}, runner, runner),
            (
                "explicit mirror",
                {"apk_mirror": explicit_mirror, "wifi_secrets": True},
                runner,
                {"STARRY_APK_REGION": "local", **custom_mirrors},
            ),
            (
                "explicit region", {"apk_region": "us"}, runner,
                {"STARRY_APK_REGION": "us"},
            ),
            (
                "explicit region and mirror",
                {"apk_region": "us", "apk_mirror": explicit_mirror},
                runner,
                {"STARRY_APK_REGION": "us", **custom_mirrors},
            ),
            (
                "hosted fallback",
                {
                    "self_hosted_owner": "another-owner",
                    "fallback_environment": "host",
                    "apk_region": "local",
                    "apk_mirror": explicit_mirror,
                },
                runner,
                {"STARRY_APK_REGION": "us"},
            ),
        )
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits", repository_owner="rcore-os",
            event_name="push",
        )
        common = {
            "name": "Synthetic check", "group": "Workspace",
            "command": command, "environment": "host", "source": "fixture.toml",
        }
        for name, options, inherited, expected in scenarios:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                checks = [
                    dict(common, id="static", phase="static", runs_on=["ubuntu-latest"]),
                    dict(
                        common, id="probe", phase="test",
                        runs_on=["self-hosted", "linux", "board"], **options,
                    ),
                ]
                plan = ci_plan._build_main_plan(checks, context)
                row = plan["workspace_matrix"]["include"][0]
                environment = {key: value for key, value in os.environ.items() if key not in tracked}
                environment.update(inherited)
                # Apply the workflow's direct matrix bindings as Actions does,
                # including empty values that overwrite the runner environment.
                environment.update(
                    (key, str(row[field]).lower() if isinstance(row[field], bool) else row[field])
                    for key, field in bindings
                )
                environment.update(
                    RUNNER_TEMP=temporary,
                    STARRY_WIFI_SSID="fixture-ssid",
                    STARRY_WIFI_PASSWORD="fixture-password",
                )
                result = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", script],
                    env=environment, capture_output=True, text=True, check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                wifi = "set" if row["wifi_secrets"] else ""
                self.assertEqual(
                    result.stdout.splitlines(),
                    [expected.get(key, "") for key in tracked] + [wifi, wifi],
                )


class ReleaseRoutingTests(unittest.TestCase):
    def test_development_does_not_attempt_publication(self):
        checks = WORKSPACE_ROOT / ".github/ci/checks/static.toml"
        for check in tomllib.loads(checks.read_text())["check"]:
            self.assertNotIn("cargo publish", check["command"])
            self.assertNotIn("release-plz", check["command"])

        prepare = CI_WORKFLOW.with_name("release-pr.yml").read_text()
        self.assertEqual(mapping_block(prepare, "on", 0).strip(), "workflow_dispatch:")
        self.assertIn("github.ref == 'refs/heads/dev'", prepare)
        self.assertIn("github.repository == 'rcore-os/tgoskits'", prepare)
        self.assertIn("command: release-pr", prepare)
        self.assertNotIn("CARGO_REGISTRY_TOKEN", prepare)

    def test_main_always_checks_the_merge_and_only_publishes_after_success(self):
        workflow = CI_WORKFLOW.with_name("release-plz.yml").read_text()
        events = mapping_block(workflow, "on", 0)
        for event in ("push", "pull_request"):
            trigger = mapping_block(events, event, 2)
            self.assertEqual(list_items_in_order(trigger, "branches", 4), ["main"])
            self.assertNotIn("paths", trigger)
        self.assertNotIn("workflow_dispatch", events)
        check = mapping_block(workflow, "preflight", 2)
        self.assertIn("tools/ci/check_release.py", check)
        self.assertIn("cargo publish --workspace --dry-run --no-verify", check)
        self.assertIn("dry_run: true", check)
        self.assertNotIn("CARGO_REGISTRY_TOKEN", check)
        self.assertNotIn(": write", check)
        publish = mapping_block(workflow, "publish", 2)
        self.assertIn("needs: preflight", publish)
        self.assertIn("github.event_name == 'push'", publish)
        self.assertIn("github.ref == 'refs/heads/main'", publish)
        self.assertIn("github.repository == 'rcore-os/tgoskits'", publish)
        self.assertIn("CARGO_REGISTRY_TOKEN", publish)
        self.assertNotIn("always()", publish)


class DuplicateEventRoutingTests(unittest.TestCase):
    def test_push_event_always_runs_without_querying_pull_request_state(self) -> None:
        result = run_route(event_name="push")

        self.assertEqual(result.should_run, "true")
        self.assertEqual(result.gh_calls, [])

    def test_pull_request_skips_when_push_has_active_matrix(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="true",
        )

        self.assertEqual(result.should_run, "false")
        self.assertIn("Duplicate pull request CI skipped", result.summary)
        self.assertTrue(
            any("actions/workflows/ci.yml/runs" in call for call in result.gh_calls)
        )
        self.assertTrue(
            any("actions/runs/101/jobs" in call for call in result.gh_calls)
        )

    def test_in_progress_push_suppresses_pull_request_before_matrix_exists(
        self,
    ) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            push_run_status="in_progress",
        )

        self.assertEqual(result.should_run, "false")
        self.assertFalse(
            any("actions/runs/101/jobs" in call for call in result.gh_calls)
        )

    def test_pending_waiting_and_requested_pushes_suppress_pull_request(self) -> None:
        for status in ("pending", "waiting", "requested"):
            with self.subTest(status=status):
                result = run_route(
                    event_name="pull_request",
                    push_runs="101\t11975\thttps://example.test/push/101",
                    push_run_status=status,
                )

                self.assertEqual(result.should_run, "false")

    def test_unknown_push_status_does_not_suppress_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            push_run_status="mystery",
        )

        self.assertEqual(result.should_run, "true")

    def test_pull_request_retries_until_push_run_is_visible(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            push_runs_after_query=2,
            push_run_status="queued",
        )

        self.assertEqual(result.should_run, "false")
        run_queries = [
            call
            for call in result.gh_calls
            if "actions/workflows/ci.yml/runs" in call
        ]
        self.assertGreaterEqual(len(run_queries), 2)

    def test_pull_request_runs_after_retry_when_no_push_appears(self) -> None:
        result = run_route(event_name="pull_request")

        self.assertEqual(result.should_run, "true")
        run_queries = [
            call
            for call in result.gh_calls
            if "actions/workflows/ci.yml/runs" in call
        ]
        self.assertEqual(len(run_queries), 10)

    def test_retarget_always_replans(self) -> None:
        result = run_route(event_name="pull_request", action="edited",
                           push_runs="101\t11975\thttps://example.test/push/101", has_active_matrix="true")
        self.assertEqual(result.should_run, "true")
        self.assertEqual(result.gh_calls, [])

    def test_plan_only_push_does_not_suppress_pull_request(self) -> None:
        self.assertIn('.name != "Verify Jenkins plan"', route_script())
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="false",
        )

        self.assertEqual(result.should_run, "true")

    def test_later_active_push_suppresses_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs=(
                "101\t11975\thttps://example.test/push/101\n"
                "202\t11976\thttps://example.test/push/202"
            ),
            active_matrix_run_ids="202",
        )

        self.assertEqual(result.should_run, "false")
        self.assertTrue(any("actions/runs/101/jobs" in call for call in result.gh_calls))
        self.assertTrue(any("actions/runs/202/jobs" in call for call in result.gh_calls))

    def test_push_query_failure_runs_pull_request(self) -> None:
        result = run_route(event_name="pull_request", run_query_exit="1")

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to query matching branch push runs", result.stdout)

    def test_push_job_query_failure_runs_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            job_query_exit="1",
        )

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to inspect branch push run", result.stdout)

    def test_push_cancelled_before_route_decision_does_not_suppress_pull_request(
        self,
    ) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="true",
            push_run_is_usable="false",
        )

        self.assertEqual(result.should_run, "true")
        self.assertTrue(
            any(
                "actions/runs/101" in call and "/jobs" not in call
                for call in result.gh_calls
            )
        )

    def test_push_recheck_failure_runs_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="true",
            push_run_query_exit="1",
        )

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to recheck branch push run", result.stdout)

    def test_any_push_recheck_failure_overrides_another_reusable_run(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs=(
                "101\t11975\thttps://example.test/push/101\n"
                "202\t11976\thttps://example.test/push/202"
            ),
            push_run_query_fail_ids="202",
            push_run_status="in_progress",
        )

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to recheck branch push run #11976", result.stdout)

    def test_fork_pull_request_runs_without_querying_base_pushes(self) -> None:
        result = run_route(
            event_name="pull_request",
            head_repository="contributor/tgoskits",
        )

        self.assertEqual(result.should_run, "true")
        self.assertEqual(result.gh_calls, [])


class ExecutionGateTests(unittest.TestCase):
    def test_repository_delegation_verifies_checks_without_triggering_jenkins(self):
        workflow = CI_WORKFLOW.read_text()
        self.assertNotIn("  gate:", workflow)
        config = mapping_block(workflow, "ci_configuration", 2)
        self.assertIn("needs: [plan_ci, publish_base, publish_axvisor_lvz]", config)
        for job in ("publish_base", "publish_axvisor_lvz"):
            self.assertIn(f"needs.{job}.result == 'success'", config)
        self.assertNotIn("github_gate.py --trigger", config)
        self.assertNotIn("jenkins-input", config)
        self.assertNotIn("secrets.JENKINS_", config)
        trigger = mapping_block(workflow, "jenkins_checks", 2)
        self.assertIn("github.event_name == 'workflow_dispatch' &&", trigger)
        self.assertEqual(workflow.count("github_gate.py --trigger"), 1)
        for marker in ("name: Jenkins / On demand", "EXPECTED_JENKINS_PLAN", "github_gate.py --trigger",
                       "actions: read", "vars.JENKINS_WEBHOOK != 'true' && secrets.JENKINS_API_TOKEN"):
            self.assertIn(marker, trigger)
        preflight = mapping_block(workflow, "jenkins_preflight", 2)
        for marker in ("RETRY_HANDOFF", "CAN_RETRY", "needs.jenkins_checks.outputs.attempt != format(",
                       "github.event.pull_request.base.sha || github.sha", "github_gate.py --repository-preflight",
                       "EXPECTED_JENKINS_PLAN"):
            self.assertIn(marker, preflight)
        for job in (trigger, preflight):
            for marker in ("Webhook dispatch", "Direct dispatch", "runs-on: ubuntu-latest"):
                self.assertIn(marker, job)
        self.assertNotIn("secrets.", preflight.split("--repository-preflight")[0])

    def test_repository_policy_is_the_native_pr_path_allowlist(self):
        import tomllib
        policy = tomllib.loads((WORKSPACE_ROOT / "scripts/jenkins/github/events.toml").read_text())
        paths = CI_WORKFLOW.read_text().split("  pull_request:", 1)[1].split("  workflow_dispatch:", 1)[0]
        expected = {line.strip()[3:-1] for line in paths.splitlines() if line.strip().startswith('- "')}
        self.assertEqual(set(policy["files"]) | {p+"**" for p in policy["directories"]} | {"!**/*.md"}, expected)

    def test_incremental_plan_requires_each_selected_check(self):
        mismatch = runpy.run_path(str(WORKSPACE_ROOT / "scripts/jenkins/github/github_bridge.py"))["plan_mismatch"]
        expected = {"incremental": ["test-starry-riscv64-qemu"], "required": {
            "starry": {"suite-pid1": "starry-qemu-riscv64", "starry-ktest-riscv64": "starry-ktest-riscv64"}}}

        def accepts(*ids):
            selected = {"starry": [{"id": key} for key in ids]}
            return not mismatch(expected, selected)

        self.assertFalse(accepts("starry-ktest-riscv64"))
        self.assertFalse(accepts("suite-other", "starry-ktest-riscv64"))
        self.assertTrue(accepts("suite-pid1", "starry-ktest-riscv64"))
        self.assertTrue(accepts("starry-qemu-riscv64", "starry-ktest-riscv64"))


    def test_validate_native_selection(self):
        script = workflow_step_script("Validate planned jobs")
        plan = dict(jenkins_checks="{}", images=json.dumps(dict(missing=[], starry=[])))
        phases = ("static", "workspace", "arceos", "starry", "axvisor")
        for phase in phases:
            plan[phase + "_required"] = "false"
            plan[phase + "_matrix"] = json.dumps(dict(include=[]))

        def accepts():
            return subprocess.run([sys.executable, "-c", script], capture_output=True,
                                  env={"PLAN": json.dumps(plan)}).returncode == 0

        self.assertTrue(accepts())
        for phase in phases:
            plan[phase + "_required"] = "true"
            self.assertFalse(accepts())
            plan[phase + "_matrix"] = json.dumps(dict(include=[dict(id="lint")]))
            self.assertTrue(accepts())
        plan["images"] = "{}"
        self.assertFalse(accepts())


class WorkflowConcurrencyTests(unittest.TestCase):
    def test_main_ci_replaces_superseded_runs_outside_protected_branches(self):
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        policy = mapping_block(workflow, "concurrency", 0)
        fields = dict(re.findall(r"^  ([a-z-]+): (.+)$", policy, re.M))

        # Metadata-only edits must not cancel an active PR run. Retargeting must supersede it.
        self.assertIn("types: [opened, synchronize, reopened, edited]", workflow)
        self.assertIn("(github.event.action != 'edited' || github.event.changes.base.ref.from)", workflow)
        # PR refs include the PR number, even for forks targeting dev.
        protected = "github.ref == 'refs/heads/main' || github.ref == 'refs/heads/dev'"
        self.assertEqual(
            fields["group"],
            "ci-${{ github.workflow }}-${{ (" + protected + ") && github.ref "
            "|| (github.event.action == 'edited' && !github.event.changes.base.ref.from && github.run_id) "
            "|| format('{0}-{1}', github.event_name, github.ref) }}",
        )
        self.assertEqual(fields["queue"], "${{ (" + protected + ") && 'max' || 'single' }}")
        self.assertEqual(fields["cancel-in-progress"], "${{ !(" + protected + ") }}")


class RouteResult:
    def __init__(
        self,
        output: str,
        summary: str,
        stdout: str,
        stderr: str,
        gh_calls: list[str],
    ):
        self.output = output
        self.summary = summary
        self.stdout = stdout
        self.stderr = stderr
        self.gh_calls = gh_calls

    @property
    def should_run(self) -> str:
        outputs = dict(line.split("=", maxsplit=1) for line in self.output.splitlines())
        return outputs["should_run"]


def run_route(
    *,
    event_name: str,
    head_repository: str = "rcore-os/tgoskits",
    action: str = "synchronize",
    push_runs: str = "",
    has_active_matrix: str = "false",
    active_matrix_run_ids: str = "",
    push_run_is_usable: str = "true",
    push_run_status: str = "completed",
    push_run_query_exit: str = "0",
    push_run_query_fail_ids: str = "",
    run_query_exit: str = "0",
    job_query_exit: str = "0",
    push_runs_after_query: int = 1,
) -> RouteResult:
    script = route_script()
    with tempfile.TemporaryDirectory() as temp_dir_name:
        temp_dir = Path(temp_dir_name)
        bin_dir = temp_dir / "bin"
        bin_dir.mkdir()
        fake_gh = bin_dir / "gh"
        fake_gh.write_text(FAKE_GH, encoding="utf-8")
        fake_gh.chmod(0o755)
        fake_sleep = bin_dir / "sleep"
        fake_sleep.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake_sleep.chmod(0o755)

        output_file = temp_dir / "output"
        summary_file = temp_dir / "summary"
        gh_log = temp_dir / "gh.log"
        env = os.environ.copy()
        env.update(
            {
                "EVENT_NAME": event_name,
                "PR_ACTION": action,
                "GITHUB_OUTPUT": str(output_file),
                "GITHUB_REPOSITORY": "rcore-os/tgoskits",
                "GITHUB_STEP_SUMMARY": str(summary_file),
                "HEAD_REPOSITORY": head_repository,
                "HEAD_SHA": "fc2a957ef330a39ef673d7364db1909fdbfe2821",
                "PATH": f"{bin_dir}{os.pathsep}{env['PATH']}",
                "PR_HEAD_REF": "fix/qemu-forward-progress",
                "FAKE_ACTIVE_MATRIX_RUN_IDS": active_matrix_run_ids,
                "FAKE_GH_LOG": str(gh_log),
                "FAKE_HAS_ACTIVE_MATRIX": has_active_matrix,
                "FAKE_JOB_QUERY_EXIT": job_query_exit,
                "FAKE_PUSH_RUNS": push_runs,
                "FAKE_PUSH_RUN_IS_USABLE": push_run_is_usable,
                "FAKE_PUSH_RUN_STATUS": push_run_status,
                "FAKE_PUSH_RUN_QUERY_EXIT": push_run_query_exit,
                "FAKE_PUSH_RUN_QUERY_FAIL_IDS": push_run_query_fail_ids,
                "FAKE_RUN_QUERY_EXIT": run_query_exit,
                "FAKE_PUSH_RUNS_AFTER_QUERY": str(push_runs_after_query),
                "FAKE_STATE_DIR": str(temp_dir),
            }
        )
        completed = subprocess.run(
            ["bash", "-c", script],
            cwd=WORKSPACE_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if completed.returncode != 0:
            raise AssertionError(
                f"route script failed with {completed.returncode}:\n{completed.stderr}"
            )
        return RouteResult(
            output_file.read_text(encoding="utf-8"),
            summary_file.read_text(encoding="utf-8")
            if summary_file.exists()
            else "",
            completed.stdout,
            completed.stderr,
            gh_log.read_text(encoding="utf-8").splitlines()
            if gh_log.exists()
            else [],
        )


def route_script() -> str:
    return workflow_step_script("Route duplicate events")


def workflow_step_script(step_name: str) -> str:
    return workflow_step_script_in(
        CI_WORKFLOW.read_text(encoding="utf-8"), step_name
    )


def workflow_step_script_in(workflow: str, step_name: str) -> str:
    step = named_step_block(workflow, step_name)
    lines = step.splitlines()
    run_index = next(
        index for index, line in enumerate(lines) if line.strip() == "run: |"
    )
    return textwrap.dedent("\n".join(lines[run_index + 1 :]))


def run_result_summary_step(
    script: str, **env_overrides: str
) -> subprocess.CompletedProcess:
    """Execute a workflow's result-summary step against a temporary summary.

    The step only reads stage results from the environment and appends to
    ``GITHUB_STEP_SUMMARY``, so a local bash run reproduces the workflow's exit
    status without touching any external state.
    """
    with tempfile.TemporaryDirectory() as temp_dir_name:
        summary = Path(temp_dir_name) / "summary"
        env = os.environ.copy()
        env.update(
            {
                "GITHUB_STEP_SUMMARY": str(summary),
                "TITLE": "fixture",
                "REVISION_LABEL": "tested revision",
                "PLAN_RESULT": "success",
                "CHECKS_RESULT": "success",
                "REVISION": "fixture",
            }
        )
        env.update(env_overrides)
        # GitHub runs `run:` steps with `bash -e`, so a failing `test` aborts
        # the step even though the script does not set errexit itself.
        return subprocess.run(
            ["bash", "-e", "-c", script],
            cwd=WORKSPACE_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )


FAKE_GH = r'''#!/usr/bin/env python3
import os
import sys
from pathlib import Path


arguments = " ".join(sys.argv[1:])
with Path(os.environ["FAKE_GH_LOG"]).open("a", encoding="utf-8") as log:
    log.write(arguments + "\n")

if "actions/workflows/ci.yml/runs" in arguments:
    query_count_file = Path(os.environ["FAKE_STATE_DIR"]) / "run-query-count"
    query_count = (
        int(query_count_file.read_text(encoding="utf-8"))
        if query_count_file.exists()
        else 0
    ) + 1
    query_count_file.write_text(str(query_count), encoding="utf-8")
    if query_count >= int(os.environ["FAKE_PUSH_RUNS_AFTER_QUERY"]):
        print(os.environ["FAKE_PUSH_RUNS"])
    sys.exit(int(os.environ["FAKE_RUN_QUERY_EXIT"]))
if "/actions/runs/" in arguments and "/jobs" in arguments:
    run_id = arguments.split("/actions/runs/", maxsplit=1)[1].split("/", maxsplit=1)[0]
    active_run_ids = os.environ["FAKE_ACTIVE_MATRIX_RUN_IDS"].split(",")
    if run_id in active_run_ids or os.environ["FAKE_HAS_ACTIVE_MATRIX"] == "true":
        print("501")
    sys.exit(int(os.environ["FAKE_JOB_QUERY_EXIT"]))
if "/actions/runs/" in arguments:
    run_id = arguments.split("/actions/runs/", maxsplit=1)[1].split()[0]
    print(
        f'{os.environ["FAKE_PUSH_RUN_STATUS"]}\t'
        f'{os.environ["FAKE_PUSH_RUN_IS_USABLE"]}'
    )
    if run_id in os.environ["FAKE_PUSH_RUN_QUERY_FAIL_IDS"].split(","):
        sys.exit(1)
    sys.exit(int(os.environ["FAKE_PUSH_RUN_QUERY_EXIT"]))

print(f"unexpected gh invocation: {arguments}", file=sys.stderr)
sys.exit(2)
'''


if __name__ == "__main__":
    unittest.main()
