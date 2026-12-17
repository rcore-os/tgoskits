#!/usr/bin/env python3

import contextlib
import importlib.util
import io
import itertools
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch
from pathlib import Path
from typing import Any

MODULE_PATH = Path(__file__).with_name("ci_plan.py")
sys.path.insert(0, str(MODULE_PATH.parent))

from ci_impact import analyze_changed_paths
from ci_suite import SUITE_ROOTS
from check_ci_routing import mapping_block, named_step_block
IMPACT_SPEC = importlib.util.spec_from_file_location(
    "ci_impact", MODULE_PATH.with_name("ci_impact.py")
)
assert IMPACT_SPEC is not None and IMPACT_SPEC.loader is not None
ci_impact = importlib.util.module_from_spec(IMPACT_SPEC)
IMPACT_SPEC.loader.exec_module(ci_impact)
SPEC = importlib.util.spec_from_file_location("ci_plan", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_plan = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_plan)
import ci_runner_profiles

# Keep matrix assertions tied to the planner's registered capabilities.  A new
# test group therefore does not require updating this test's fixture list.
MAIN_TEST_GROUPS = tuple(ci_plan.TEST_GROUP_OUTPUT_PREFIXES)
MAIN_TEST_PREFIXES = tuple(ci_plan.TEST_GROUP_OUTPUT_PREFIXES.values())


def main_test_rows(plan: dict) -> list[dict]:
    return [
        row
        for prefix in MAIN_TEST_PREFIXES
        for row in plan[f"{prefix}_matrix"]["include"]
    ]


def board_type_by_board_name() -> dict[str, str]:
    """Map registered board routes to their physical board_type declarations."""
    board_types: dict[str, str] = {}
    for suite_root in SUITE_ROOTS.values():
        for config in (ci_plan.WORKSPACE_ROOT / suite_root).rglob("board-*.toml"):
            name = config.stem.removeprefix("board-")
            board_types.setdefault(name, tomllib.loads(config.read_text()).get("board_type", ""))
    return board_types


def selected_test_cases(command: str) -> set[str]:
    tokens = shlex.split(command, comments=True)
    cases = set()
    for index, token in enumerate(tokens):
        if token == "--test-case" and index + 1 < len(tokens):
            cases.update(tokens[index + 1].split(","))
        elif token.startswith("--test-case="):
            cases.update(token.partition("=")[2].split(","))
    return cases


class CiPlanTests(unittest.TestCase):
    def test_manual_starry_app_selection_preserves_execution_and_rejects_missing_coverage(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            manifest = root / "apps.toml"
            manifest.write_text('''schema_version = 3
phase = "starry_apps"
group = "Starry Apps"

[[check]]
id = "smoke-x"
name = "X smoke"
cache_key = "fixture-x"
command = "cargo xtask starry app qemu --all --arch x86_64"

[[check]]
id = "smoke-a"
name = "A smoke"
cache_key = "fixture-a"
command = "cargo xtask starry app qemu --all --arch aarch64"

[[check]]
id = "nix-host"
name = "Nix host"
runner = "ubuntu-host"
command = "cargo xtask starry app qemu -t nixos --arch x86_64 --cap nix"

[[check]]
id = "full-lint"
name = "Full lint"
events = ["schedule"]
enable_boolean_input = "run_clippy_all"
command = "cargo xtask clippy --all"
''')
            for app, arches in (("alpha", ("x86_64", "aarch64")), ("tools/beta", ("x86_64",))):
                case = root / "apps/starry" / app
                case.mkdir(parents=True)
                for arch in arches:
                    (case / f"qemu-{arch}.toml").write_text("args = []\n")
            manual = ci_plan.PlanContext(
                repository="example/project", repository_owner="example",
                event_name="workflow_dispatch",
            )
            scheduled = ci_plan.replace(manual, event_name="schedule")
            with patch.object(ci_plan, "WORKSPACE_ROOT", root), patch.object(ci_plan, "STARRY_APPS_MANIFEST", manifest):
                def rows(context=manual, apps=(), arches=()):
                    return ci_plan.build_starry_apps_plan(context, apps, arches)["starry_apps_matrix"]["include"]

                original = rows()
                self.assertEqual(len(original), 3)
                self.assertEqual(len(rows(scheduled)), 4)
                selected = rows(apps=("alpha", "alpha"))
                self.assertEqual(len(selected), 2)
                self.assertEqual(len({row["id"] for row in selected}), 2)
                for row, template in zip(selected, original[:2]):
                    arch = template["command"].split()[-1]
                    self.assertEqual(row["command"], f"cargo xtask starry app qemu -t alpha --arch {arch}")
                    self.assertEqual(
                        {k: v for k, v in row.items() if k not in {"id", "name", "command"}},
                        {k: v for k, v in template.items() if k not in {"id", "name", "command"}},
                    )
                self.assertEqual(rows(arches=("aarch64",)), [original[1]])
                self.assertEqual(rows(arches=("x86_64",)), [original[0], original[2]])
                self.assertEqual(rows(apps=("nixos",)), [original[2]])
                self.assertEqual(len(rows(apps=("tools/beta",))), 1)
                self.assertEqual(len(rows(apps=("alpha",), arches=("aarch64",))), 1)
                lint = ci_plan.replace(manual, enabled_boolean_inputs=frozenset({"run_clippy_all"}))
                self.assertEqual(rows(lint, apps=("alpha",))[-1]["command"], "cargo xtask clippy --all")
                for apps, arches in (
                    (("missing",), ()), (("../alpha",), ()), (("alpha;true",), ()),
                    (("tools",), ()), (("tools/beta",), ("aarch64",)),
                    (("alpha",), ("unknown",)), (("nixos",), ("aarch64",)),
                ):
                    with self.subTest(apps=apps, arches=arches), self.assertRaises(ci_plan.PlanError):
                        rows(apps=apps, arches=arches)
                with self.assertRaises(ci_plan.PlanError):
                    rows(scheduled, apps=("alpha",))
                with self.assertRaises(ci_plan.PlanError):
                    rows(scheduled, arches=("aarch64",))

    def test_starry_apps_plan_excludes_performance_checks(self):
        benchmark_ids = {
            check["id"]
            for check in ci_plan.load_catalog((ci_plan.BENCHMARK_MANIFEST,))
        }
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )
        plan = ci_plan.build_starry_apps_plan(context)

        self.assertEqual(set(plan), {"starry_apps_matrix"})
        rows = plan["starry_apps_matrix"]["include"]
        self.assertTrue(rows)
        self.assertTrue(all(row["group"] == "Starry Apps" for row in rows))
        self.assertTrue({row["id"] for row in rows}.isdisjoint(benchmark_ids))
        self.assertFalse(any(row["performance_report"] for row in rows))

    def test_axvisor_nightly_plan_excludes_performance_checks(self):
        benchmark_ids = {
            check["id"]
            for check in ci_plan.load_catalog((ci_plan.BENCHMARK_MANIFEST,))
        }
        for event in ("schedule", "workflow_dispatch"):
            with self.subTest(event=event):
                context = ci_plan.PlanContext(
                    repository="rcore-os/tgoskits",
                    repository_owner="rcore-os",
                    event_name=event,
                )
                plan = ci_plan.build_axvisor_nightly_plan(context)
                rows = plan["axvisor_matrix"]["include"]

                self.assertEqual(set(plan), {"axvisor_matrix"})
                self.assertTrue(rows)
                self.assertTrue({row["id"] for row in rows}.isdisjoint(benchmark_ids))
                self.assertFalse(any(row["performance_report"] for row in rows))
                self.assertTrue(all(row["group"] == "AxVisor" for row in rows))

                # The default main CI matrix never schedules nightly or benchmark rows.
                main = ci_plan.build_main_plan(context)
                main_ids = {
                    row["id"] for row in main["axvisor_matrix"]["include"]
                }
                self.assertTrue(main_ids)
                self.assertTrue(main_ids.isdisjoint({row["id"] for row in rows}))

    def test_benchmarks_plan_owns_every_benchmark_matrix(self):
        checks = ci_plan.load_catalog((ci_plan.BENCHMARK_MANIFEST,))
        expected_ids = {check["id"] for check in checks}
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )

        plan = ci_plan.build_benchmarks_plan(context)

        self.assertEqual(
            set(plan),
            {
                "prepare_matrix",
                "arceos_performance_matrix",
                "axvisor_performance_matrix",
                "starry_performance_matrix",
                "starry_board_performance_matrix",
            },
        )
        arceos_rows = plan["arceos_performance_matrix"]["include"]
        axvisor_rows = plan["axvisor_performance_matrix"]["include"]
        starry_qemu_rows = plan["starry_performance_matrix"]["include"]
        starry_board_rows = plan["starry_board_performance_matrix"]["include"]
        self.assertTrue(arceos_rows)
        self.assertTrue(axvisor_rows)
        self.assertTrue(starry_qemu_rows)
        self.assertTrue(starry_board_rows)

        rows = arceos_rows + axvisor_rows + starry_qemu_rows + starry_board_rows
        self.assertEqual(len(rows), len(expected_ids))
        self.assertEqual({row["id"] for row in rows}, expected_ids)
        self.assertTrue(all(row["performance_report"] for row in rows))
        self.assertTrue(
            all(
                row["group"] == ci_plan.ARCEOS_BENCHMARK_GROUP
                for row in arceos_rows
            )
        )
        self.assertTrue(
            all("board" in row["runs_on"] for row in arceos_rows)
        )
        self.assertTrue(
            all(row["resource_group"] for row in arceos_rows)
        )
        self.assertTrue(
            all(not row["download_xtask_bin_artifact"] for row in arceos_rows)
        )
        self.assertTrue(
            all(
                row["group"] == ci_plan.AXVISOR_BENCHMARK_GROUP
                for row in axvisor_rows
            )
        )
        starry_rows = starry_qemu_rows + starry_board_rows
        self.assertTrue(
            all(
                row["group"] == ci_plan.STARRY_APPS_BENCHMARK_GROUP
                for row in starry_rows
            )
        )
        self.assertTrue(
            all("board" not in row["runs_on"] for row in starry_qemu_rows)
        )
        self.assertTrue(
            all("board" in row["runs_on"] for row in starry_board_rows)
        )
        self.assertTrue(
            all(row["download_xtask_bin_artifact"] for row in starry_rows)
        )
        self.assertTrue(
            all(
                row["performance_artifact_prefix"] == "axvisor-nightly-performance"
                for row in axvisor_rows
            )
        )
        self.assertTrue(
            all(
                row["performance_artifact_prefix"] == "arceos-nightly-performance"
                for row in arceos_rows
            )
        )
        self.assertTrue(
            all(
                row["performance_artifact_prefix"]
                == "starry-apps-nightly-performance"
                for row in starry_rows
            )
        )
        producer, = plan["prepare_matrix"]["include"]
        self.assertTrue(producer["upload_xtask_bin_artifact"])
        self.assertEqual(producer["command"], "cargo build -p tg-xtask")
        for row in starry_rows:
            self.assertEqual(
                row["xtask_bin_artifact_name"],
                producer["xtask_bin_artifact_name"],
            )

        with self.assertRaises(ci_plan.PlanError):
            ci_plan.build_benchmarks_plan(
                ci_plan.replace(context, event_name="pull_request")
            )

    def test_benchmark_manifest_auto_enables_nightly_and_reports(self):
        checks = ci_plan.load_catalog((ci_plan.BENCHMARK_MANIFEST,))
        self.assertTrue(checks)
        for check in checks:
            self.assertTrue(check["nightly_only"])
            self.assertTrue(check["performance_report"])

    def test_axvisor_nightly_manifest_is_nightly_only_without_reports(self):
        checks = ci_plan.load_catalog((ci_plan.AXVISOR_NIGHTLY_MANIFEST,))
        self.assertTrue(checks)
        for check in checks:
            self.assertTrue(check["nightly_only"])
            self.assertFalse(check.get("performance_report", False))

    def test_requires_mkimage_reaches_the_board_matrix_row(self):
        # The disabled AKA-00 tennis YOLO benchmark was the only check that
        # needed `mkimage`, so the manifest-to-matrix plumbing is covered with a
        # fixture instead of a live registration.
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )

        check = ci_plan._validate_check(
            {
                "id": "board-check",
                "name": "Board check",
                "group": "Starry Apps",
                "command": "true",
                "requires_mkimage": True,
            },
            "fixture:1",
        )
        # `load_catalog` attaches the owning manifest after validation, so the
        # fixture check sets the same field before it is normalized into a row.
        check["source"] = str(
            ci_plan.BENCHMARK_MANIFEST.relative_to(ci_plan.WORKSPACE_ROOT)
        )

        row = ci_plan._normalize_check(check, context)

        self.assertTrue(row["requires_mkimage"])

    def test_disabled_tennis_yolo_benchmark_stays_out_of_the_plan(self):
        disabled_id = "starry-performance-tennis-yolo-aka-00-sg2002"
        checks = ci_plan.load_catalog((ci_plan.BENCHMARK_MANIFEST,))

        self.assertNotIn(disabled_id, {check["id"] for check in checks})
        self.assertNotIn(
            "aka00-tennis-yolo",
            {
                case
                for check in checks
                for registration in check.get("suite", ())
                for case in registration.get("cases", ())
            },
        )

        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )
        plan = ci_plan.build_benchmarks_plan(context)
        board_rows = plan["starry_board_performance_matrix"]["include"]

        self.assertTrue(board_rows)
        self.assertNotIn(disabled_id, {row["id"] for row in board_rows})

    def test_check_manifest_rejects_non_boolean_requires_mkimage(self):
        with self.assertRaisesRegex(ci_plan.PlanError, "requires_mkimage"):
            ci_plan._validate_check(
                {
                    "id": "board-check",
                    "name": "Board check",
                    "command": "true",
                    "requires_mkimage": "true",
                },
                "fixture:1",
            )

    def test_check_manifests_do_not_declare_removed_booleans(self):
        for manifest in sorted(ci_plan.CHECKS_ROOT.rglob("*.toml")):
            with self.subTest(manifest=manifest.name):
                document = tomllib.loads(manifest.read_text(encoding="utf-8"))
                for check in document.get("check", []):
                    self.assertNotIn("nightly_only", check)
                    self.assertNotIn("performance_report", check)

    def test_main_ci_never_runs_axvisor_nightly_only_cases(self):
        nightly_ids = {
            check["id"]
            for manifest in (ci_plan.AXVISOR_NIGHTLY_MANIFEST, ci_plan.BENCHMARK_MANIFEST)
            for check in ci_plan.load_catalog((manifest,))
        }
        for event in ("pull_request", "push", "workflow_dispatch", "schedule"):
            with self.subTest(event=event):
                context = ci_plan.replace(self.upstream, event_name=event)
                plan = ci_plan.build_main_plan(context)
                rows = main_test_rows(plan)
                self.assertTrue(rows)
                self.assertTrue({row["id"] for row in rows}.isdisjoint(nightly_ids))
                self.assertTrue(all(not row.get("nightly_only", False) for row in rows))
                axvisor_rows = plan["axvisor_matrix"]["include"]
                commands = "\n".join(row["command"] for row in axvisor_rows)
                self.assertNotIn("timer-stress", commands)
                self.assertNotIn("ivshmem-benchmark", commands)
                self.assertNotIn("orangepi-5-plus-vcpu-perf", commands)
                self.assertNotIn("--test-case ping", commands)
                self.assertNotIn(
                    "--board orangepi-5-plus-linux,orangepi-5-plus-starry",
                    commands,
                )
                merged = next(
                    row
                    for row in axvisor_rows
                    if row["id"] == "test-axvisor-aarch64-qemu-http-ivshmem"
                )
                self.assertEqual(merged["name"], "QEMU aarch64 · HTTP + ivshmem")
                self.assertEqual(
                    selected_test_cases(merged["command"]),
                    {
                        "qemu/aarch64/http-control-plane",
                        "qemu/aarch64/ivshmem-mesh",
                        "qemu/aarch64/ivshmem-mix",
                        "qemu/aarch64/ivshmem-smoke",
                    },
                )
                self.assertTrue(
                    {
                        "test-axvisor-aarch64-qemu-http-control-plane-browser-console-ivc",
                        "test-axvisor-aarch64-qemu-ivshmem-mix",
                    }.isdisjoint(row["id"] for row in axvisor_rows)
                )
                active_commands = "\n".join(
                    line for line in commands.splitlines()
                    if not line.lstrip().startswith("#")
                )
                self.assertRegex(
                    active_commands,
                    r"--test-case[^\n]*qemu/aarch64/general(?:[,\s]|$)",
                )
                obsolete_ivshmem_cases = {
                    "qemu/aarch64/ivc",
                    "qemu/aarch64/ivc-local",
                    "qemu/aarch64/ivc-arceos",
                    "qemu/aarch64/ivc-starry",
                    "qemu/aarch64/ivc-group",
                    "qemu/aarch64/ivshmem-pci",
                }
                self.assertTrue(
                    obsolete_ivshmem_cases.isdisjoint(selected_test_cases(commands))
                )
                self.assertIn("qemu/aarch64/ivshmem-mesh", selected_test_cases(commands))
                # The ordinary CI check keeps the native StarryOS board suite but no
                # longer registers the single-guest AxVisor smokes.
                self.assertIn(
                    "cargo xtask starry test board --board orangepi-5-plus",
                    commands,
                )

    def test_benchmark_suite_path_resolves_to_registered_axvisor_check(self) -> None:
        path = (
            "benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf/"
            "performance/board-orangepi-5-plus-vcpu-perf.toml"
        )

        selections = ci_plan.resolve_suite_selections(
            ci_plan.WORKSPACE_ROOT,
            ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
            [path],
        )

        self.assertEqual(len(selections), 1)
        self.assertEqual(
            selections[0].template_id,
            "test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf",
        )
        # The benchmark now runs as an `axvm` axtest target on the board, so the
        # routed command is the registered ktest execution unit.
        self.assertIn(
            "cargo xtask ktest board -p axvm --test vcpu_perf",
            selections[0].command,
        )
        self.assertIn(
            "--config benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf/"
            "build-aarch64-unknown-none-softfloat.toml",
            selections[0].command,
        )
        self.assertIn(
            "--board-config benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf/"
            "performance/board-orangepi-5-plus-vcpu-perf.toml",
            selections[0].command,
        )

    def test_migrated_axvisor_suite_path_resolves_to_nightly_check(self) -> None:
        path = (
            "apps/axvisor/normal/qemu-timer-stress/gicv3-timer-stress/qemu-aarch64.toml"
        )

        selections = ci_plan.resolve_suite_selections(
            ci_plan.WORKSPACE_ROOT,
            ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
            [path],
        )

        self.assertEqual(len(selections), 1)
        self.assertEqual(
            selections[0].template_id,
            "test-axvisor-aarch64-qemu-gicv3-timer-stress",
        )
        self.assertIn("axvisor app qemu", selections[0].command)
        self.assertIn("--app qemu-timer-stress/gicv3-timer-stress", selections[0].command)

    def test_nightly_only_suite_changes_keep_static_checks_without_running_board(self):
        # Only registered nightly suites route here; disabled suites fail planning.
        for path in (
            "apps/axvisor/normal/qemu-timer-stress/gicv3-timer-stress/qemu-aarch64.toml",
            "benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/board-orangepi-5-plus-ivshmem-benchmark.toml",
            "benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf/performance/board-orangepi-5-plus-vcpu-perf.toml",
            "benchmarks/axvisor/board-orangepi-5-plus/task-switch/board-orangepi-5-plus-task-switch.toml",
            "benchmarks/starry/block-rw-bench/board-orangepi-5-plus.toml",
            "benchmarks/starry/qemu/ltp-hackbench/qemu-x86_64-benchmark.toml",
            "apps/arceos/component-bench/board-orangepi-5-plus.toml",
        ):
            with self.subTest(path=path):
                context = ci_plan.replace(
                    self.upstream,
                    impact=ci_plan.CiImpact(
                        full=False, reason="fixture", changed_paths=(path,),
                        test_suite_paths=(path,), exclusive=True,
                    ),
                )
                plan = ci_plan.build_main_plan(context)
                self.assertTrue(plan["static_required"])
                self.assertFalse(main_test_rows(plan))
                self.assertFalse(plan["arceos_required"])
                self.assertFalse(plan["axvisor_required"])
                self.assertFalse(plan["starry_required"])

    def test_benchmark_starry_path_resolves_to_registered_benchmark_check(self):
        cases = {
            "benchmarks/starry/block-rw-bench/board-orangepi-5-plus.toml": (
                "starry-performance-block-rw-orangepi-5-plus",
                "-t benchmark/block-rw-bench",
            ),
            "benchmarks/starry/qemu/ltp-hackbench/qemu-x86_64-benchmark.toml": (
                "starry-performance-ltp-hackbench",
                "--qemu-config qemu-x86_64-benchmark.toml",
            ),
            "benchmarks/starry/orangepi-5-plus-uvc-rknn/configs/board-orangepi-5-plus-bench.toml": (
                "starry-performance-uvc-rknn-orangepi-5-plus",
                "--board-config configs/board-orangepi-5-plus-bench.toml",
            ),
        }
        for path, (template_id, fragment) in cases.items():
            with self.subTest(path=path):
                selections = ci_plan.resolve_suite_selections(
                    ci_plan.WORKSPACE_ROOT,
                    ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
                    [path],
                )
                self.assertEqual(len(selections), 1)
                self.assertEqual(selections[0].template_id, template_id)
                self.assertIn(fragment, selections[0].command)

    def test_benchmark_arceos_registered_paths_select_board_check(self) -> None:
        checks = ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS)
        arceos_checks = [
            check
            for check in checks
            if check["phase"] == "benchmark"
            and check["group"] == ci_plan.ARCEOS_BENCHMARK_GROUP
        ]
        self.assertTrue(arceos_checks)

        for check in arceos_checks:
            suite, = check["suite"]
            for path in suite["paths"]:
                with self.subTest(check_id=check["id"], path=path):
                    selections = ci_plan.resolve_suite_selections(
                        ci_plan.WORKSPACE_ROOT,
                        checks,
                        [path],
                    )
                    self.assertEqual(
                        [
                            (selection.template_id, selection.command)
                            for selection in selections
                        ],
                        [(check["id"], check["command"].strip())],
                    )

    def test_functional_smoke_path_does_not_route_to_the_nightly_benchmark_check(
        self,
    ):
        path = "apps/starry/generated-app/config.toml"
        context = ci_plan.replace(
            self.upstream,
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(path,),
                ignored_apps=(path,),
            ),
        )

        plan = ci_plan.build_main_plan(context)

        self.assertEqual(plan["starry_matrix"]["include"], [])
        self.assertFalse(plan["starry_required"])

    def test_axvisor_nightly_rejects_incremental_pr_mode(self):
        with self.assertRaises(ci_plan.PlanError):
            ci_plan.build_axvisor_nightly_plan(self.upstream)

    def test_axvisor_nightly_preserves_runner_owner_restrictions(self):
        context = ci_plan.PlanContext(
            repository="example/tgoskits",
            repository_owner="example",
            event_name="workflow_dispatch",
        )
        rows = ci_plan.build_axvisor_nightly_plan(context)["axvisor_matrix"]["include"]
        self.assertTrue(rows)
        self.assertTrue(all("self-hosted" not in row["runs_on"] for row in rows))

    def setUp(self) -> None:
        self.upstream = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            base_ref="dev",
        )

    def test_main_plan_has_unique_checks_in_required_groups(
        self,
    ) -> None:
        plan = ci_plan.build_main_plan(self.upstream)

        self.assertTrue(plan["static_required"])
        static_rows = self.assert_unique_ids(plan["static_matrix"]["include"])
        test_rows = self.assert_unique_ids(main_test_rows(plan))
        self.assertNotIn("test_matrix", plan)
        self.assertTrue(static_rows.keys().isdisjoint(test_rows))
        for prefix, group in zip(MAIN_TEST_PREFIXES, MAIN_TEST_GROUPS, strict=True):
            group_rows = plan[f"{prefix}_matrix"]["include"]
            self.assertTrue(plan[f"{prefix}_required"])
            self.assertTrue(group_rows)
            self.assertTrue(all(row["group"] == group for row in group_rows))
        self.assertTrue(
            all(
                not row["name"].startswith(f"{row['group']} / ")
                for row in test_rows.values()
            )
        )

    def test_pull_request_crate_impact_selects_every_check_for_matching_os(
        self,
    ) -> None:
        common = {
            "name": "Synthetic check",
            "group": "Workspace",
            "phase": "test",
            "command": "true",
            "environment": "host",
            "runs_on": ["ubuntu-latest"],
            "source": "fixture.toml",
        }
        checks = [
            dict(common, id="static", phase="static"),
            dict(common, id="shared"),
            dict(
                common,
                id="local",
                group="ArceOS",
                impact_targets=["arceos:x86_64"],
            ),
            # Display groups do not own OS impact. An OS-wide change also
            # selects a dependent check hosted by another group/architecture.
            dict(
                common,
                id="cross-group",
                group="AxVisor",
                impact_targets=["arceos:riscv64"],
            ),
            dict(
                common,
                id="unrelated",
                group="Starry",
                impact_targets=["starry:x86_64"],
            ),
        ]
        context = ci_plan.replace(
            self.upstream,
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=("components/shared-hal/src/lib.rs",),
                changed_packages=("shared-hal",),
                affected_packages=("shared-hal",),
                affected_oses=("arceos",),
                targets=("arceos:x86_64",),
            ),
        )

        plan = ci_plan._build_main_plan(checks, context)
        rows = self.assert_unique_ids(main_test_rows(plan))

        self.assertEqual(set(rows), {"shared", "local", "cross-group"})
        self.assertTrue(plan["workspace_required"])
        self.assertTrue(plan["arceos_required"])
        self.assertFalse(plan["starry_required"])
        self.assertTrue(plan["axvisor_required"])

    def test_workspace_package_inputs_select_standalone_checks(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            checks = root / "checks.toml"
            manifest = """\
schema_version = 3
phase = "test"
group = "AxVisor"

[[check]]
id = "workspace"
name = "Workspace checks"
group = "Workspace"
command = "run-workspace"

[[check]]
id = "run-image"
name = "Image boot"
command = "prepare-image && run-image"
impact_packages = ["image-app", "runtime-fixture", "managed-app", "suite-fixture"]

[[check]]
id = "starry-suite"
name = "Starry suite"
group = "Starry"
command = "cargo xtask starry test qemu --arch aarch64"
impact_targets = ["starry:aarch64"]
impact_packages = ["suite-fixture"]
[[check.suite]]
kind = "starry-qemu"
arch = "aarch64"
"""
            checks.write_text(manifest)
            prepare = root / "static.toml"
            prepare.write_text("""\
schema_version = 3
phase = "static"
group = "Static"
[[check]]
id = "prepare"
name = "Prepare"
command = "build-tool"
upload_xtask_bin_artifact = true
""")
            suite = Path("test-suit/starryos/qemu/example/qemu-aarch64.toml")
            (root / suite.parent).mkdir(parents=True)
            (root / suite).touch()
            (root / suite.parent / "build-aarch64-unknown-none-softfloat.toml").touch()
            suite_command = "cargo xtask starry test qemu --arch aarch64"
            exact_command = f"{suite_command} --test-case qemu/example"

            package_dirs = {
                "image-app": "apps/image",
                "ordinary-app": "apps/image-ordinary",
                "managed-app": "apps/managed",
                "runtime-fixture": "fixtures/runtime",
                "external-fixture": "fixtures/external",
                "suite-fixture": str(suite.parent / "payload"),
                **{name: name for name in ci_impact.OS_ROOT_PACKAGES.values()},
            }
            packages = [
                {
                    "id": name,
                    "name": name,
                    "manifest_path": str(root / path / "Cargo.toml"),
                }
                for name, path in package_dirs.items()
            ]
            members = [name for name in package_dirs if name != "external-fixture"]
            metadata = {"workspace_members": members, "packages": packages}
            graph = dict(metadata, resolve={"nodes": [{"id": name} for name in members]})
            graphs = dict.fromkeys(ci_impact.ARCH_TARGETS, graph)
            metadata_result = subprocess.CompletedProcess(
                [], 0, stdout=json.dumps(metadata), stderr="",
            )
            output = root / "outputs"
            argv = [
                "ci_plan.py", "--mode", "main",
                "--repository", "rcore-os/tgoskits", "--repository-owner", "rcore-os",
                "--event-name", "pull_request", "--since-ref", "base",
                "--output-file", str(output), "--summary-file", str(root / "summary"),
            ]

            def run(paths: list[Path]) -> tuple[int, str]:
                output.unlink(missing_ok=True)
                stderr = io.StringIO()
                with (
                    patch.object(ci_plan, "WORKSPACE_ROOT", root),
                    patch.object(ci_plan, "MAIN_PLAN_MANIFESTS", (prepare, checks)),
                    patch.object(sys, "argv", argv),
                    patch("ci_impact.changed_paths_since", return_value=paths),
                    patch("ci_impact.load_metadata_by_arch", return_value=graphs),
                    patch(
                        "ci_impact.CI_OWNED_APP_INPUTS",
                        ((Path("apps/managed"), "starry:qemu:aarch64"),),
                    ),
                    patch.object(subprocess, "run", return_value=metadata_result),
                    contextlib.redirect_stderr(stderr),
                ):
                    result = ci_plan.main()
                return result, stderr.getvalue()

            source = Path("apps/image/src/main.rs")
            config = Path("fixtures/runtime/build.toml")
            shared = Path("test-suit/host-initramfs/marker")
            ordinary = Path("apps/image-ordinary/src/main.rs")
            for paths, selects_image, expected_suite in (
                ([source], True, None),
                ([Path("apps/image/build.toml")], True, None),
                ([config], True, None),
                ([Path("apps/managed/src/main.rs")], True, suite_command),
                ([suite.parent / "payload/src/main.rs"], True, suite_command),
                ([shared], True, suite_command),
                ([ordinary], False, None),
                ([suite], False, exact_command),
                ([suite, source, config, ordinary], True, exact_command),
            ):
                with self.subTest(paths=paths):
                    result, stderr = run(paths)
                    self.assertEqual(result, 0, stderr)
                    plan = {
                        name: json.loads(value)
                        for name, value in (
                            line.split("=", 1) for line in output.read_text().splitlines()
                        )
                    }
                    rows = self.assert_unique_ids(main_test_rows(plan))
                    self.assertEqual("run-image" in rows, selects_image)
                    if selects_image:
                        self.assertEqual(
                            rows["run-image"]["command"], "prepare-image && run-image"
                        )
                    self.assertEqual(
                        [row["command"] for row in rows.values() if row["group"] == "Starry"],
                        [expected_suite] if expected_suite else [],
                    )

            checks.write_text(
                manifest.replace('"image-app"', '"missing", "external-fixture"')
            )
            result, stderr = run([source])
            self.assertEqual(result, 1)
            self.assertIn("unknown workspace packages", stderr)
            self.assertIn("external-fixture", stderr)
            self.assertIn("missing", stderr)

    def test_change_verification_cli_shares_topic_scope_and_keeps_full_branches(self) -> None:
        incremental = ci_plan.CiImpact(
            full=False,
            reason="fixture",
            changed_paths=("components/shared/src/lib.rs",),
        )
        whitelist = analyze_changed_paths(
            ci_plan.WORKSPACE_ROOT, [Path("scripts/test/std_crates.csv")], {}
        )
        self.assertTrue(whitelist.full)

        reference = None
        for event, git_ref, impact, uses_since in (
            ("pull_request", "refs/pull/1/merge", incremental, True),
            ("push", "refs/heads/topic", incremental, True),
            ("push", "refs/heads/topic", whitelist, False),
            ("push", "refs/heads/dev", incremental, False),
            ("push", "refs/heads/main", incremental, False),
            ("push", "refs/tags/v1", incremental, False),
            ("push", "", incremental, False),
            ("workflow_dispatch", "refs/heads/topic", incremental, False),
        ):
            with self.subTest(event=event, git_ref=git_ref, uses_since=uses_since):
                with tempfile.TemporaryDirectory() as temporary:
                    output = Path(temporary) / "outputs"
                    argv = [
                        "ci_plan.py", "--mode", "main",
                        "--repository", "rcore-os/tgoskits",
                        "--repository-owner", "rcore-os",
                        "--head-repository", "rcore-os/tgoskits",
                        "--event-name", event, "--base-ref", "dev",
                        "--since-ref", "fixture-base", "--output-file", str(output),
                    ]
                    with (
                        patch.dict(os.environ, {"GITHUB_REF": git_ref}),
                        patch.object(sys, "argv", argv),
                        patch.object(ci_plan, "analyze_pull_request", return_value=impact),
                        contextlib.redirect_stdout(io.StringIO()),
                        contextlib.redirect_stderr(io.StringIO()),
                    ):
                        self.assertEqual(ci_plan.main(), 0)
                    plan = {
                        name: json.loads(value)
                        for name, value in (
                            line.split("=", 1) for line in output.read_text().splitlines()
                        )
                    }
                rows = self.assert_unique_ids(plan["workspace_matrix"]["include"])
                self.assertEqual(
                    "$SINCE_REF" in shlex.split(rows["test-with-std"]["command"], comments=True),
                    uses_since,
                )
                selected = {(row["id"], row["command"]) for row in main_test_rows(plan)}
                if event == "pull_request":
                    reference = selected
                elif event == "push" and git_ref == "refs/heads/topic" and not impact.full:
                    self.assertEqual(selected, reference)

    def test_workspace_checks_share_the_planner_checkout_depth_and_artifact(self) -> None:
        workflow = (ci_plan.WORKSPACE_ROOT / ".github/workflows/ci.yml").read_text(
            encoding="utf-8"
        )
        depth = re.search(
            r"(?m)^  CI_INCREMENTAL_FETCH_DEPTH: '([1-9][0-9]*)'$",
            mapping_block(workflow, "env", 0),
        )
        self.assertIsNotNone(depth)
        checkout = named_step_block(mapping_block(workflow, "plan_ci", 2), "Checkout code")
        self.assertIn("fetch-depth: ${{ env.CI_INCREMENTAL_FETCH_DEPTH }}", checkout)

        with patch.dict(os.environ):
            os.environ.pop("CI_INCREMENTAL_FETCH_DEPTH", None)
            default = ci_plan.build_main_plan(self.upstream)
            os.environ["CI_INCREMENTAL_FETCH_DEPTH"] = "37"
            configured = ci_plan.build_main_plan(self.upstream)

        for plan, expected_depth in ((default, depth[1]), (configured, "37")):
            rows = self.assert_unique_ids(plan["workspace_matrix"]["include"])
            producers = [
                row["xtask_bin_artifact_name"]
                for row in plan["static_matrix"]["include"]
                if row["upload_xtask_bin_artifact"]
            ]
            for check_id in ("run-clippy", "test-with-std"):
                row = rows[check_id]
                with self.subTest(check=check_id, depth=expected_depth):
                    self.assertEqual(row["fetch_depth"], expected_depth)
                    self.assertTrue(row["download_xtask_bin_artifact"])
                    self.assertEqual(producers, [row["xtask_bin_artifact_name"]])

    def test_app_only_impact_does_not_select_runtime_checks(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            base_ref="dev",
            impact=ci_plan.CiImpact(
                full=False,
                reason="only ignored app paths changed",
                changed_paths=("apps/starry/demo/main.c",),
                ignored_apps=("apps/starry/demo/main.c",),
            ),
        )

        plan = ci_plan.build_main_plan(context)
        rows = self.assert_unique_ids(main_test_rows(plan))

        self.assert_selects_full_group(rows, "Workspace")
        self.assertEqual({row["group"] for row in rows.values()}, {"Workspace"})
        self.assertTrue(plan["workspace_required"])
        for prefix in ("arceos", "starry", "axvisor"):
            self.assertFalse(plan[f"{prefix}_required"])
            self.assertEqual(plan[f"{prefix}_matrix"]["include"], [])

    def test_non_pr_events_ignore_impact_and_preserve_full_matrix(self) -> None:
        impact = ci_plan.CiImpact(
            full=False,
            reason="must be ignored outside pull requests",
            changed_paths=("components/axcpu/src/arch/aarch64/mod.rs",),
            targets=("axvisor:aarch64",),
        )
        for event_name in ("push", "workflow_dispatch"):
            with self.subTest(event=event_name):
                baseline = ci_plan.build_main_plan(
                    ci_plan.PlanContext(
                        repository="rcore-os/tgoskits",
                        repository_owner="rcore-os",
                        event_name=event_name,
                    )
                )
                with_impact = ci_plan.build_main_plan(
                    ci_plan.PlanContext(
                        repository="rcore-os/tgoskits",
                        repository_owner="rcore-os",
                        event_name=event_name,
                        impact=impact,
                    )
                )

                self.assertEqual(with_impact, baseline)
                self.assert_unique_ids(main_test_rows(with_impact))

    def test_external_suite_paths_preserve_whole_checks_and_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as temporary, patch.object(
            ci_plan, "WORKSPACE_ROOT", Path(temporary)
        ):
            root = Path(temporary)
            suite = SUITE_ROOTS["starry"] / "example"
            runtime = SUITE_ROOTS["starry"] / "runtime"
            (root / suite / "shared").mkdir(parents=True)
            (root / suite / "shared/run.sh").touch()
            (root / runtime).mkdir(parents=True)
            target = ci_impact.ARCH_TARGETS["aarch64"]
            (root / runtime / "qemu-aarch64.toml").touch()
            (root / runtime / f"build-{target}.toml").touch()
            for arch in ("aarch64", "riscv64"):
                (root / suite / f"{arch}.config").touch()
            static = root / "static.toml"
            static.write_text(
                '''schema_version = 3
phase = "static"
group = "Static"

[[check]]
id = "producer"
name = "Producer"
command = "prepare"
upload_xtask_bin_artifact = true

[[check]]
id = "lint"
name = "Lint"
command = "lint"
''',
                encoding="utf-8",
            )
            manifest = root / "example.toml"
            manifest.write_text(
                f'''schema_version = 3
phase = "test"
group = "Starry"

[[check]]
id = "check-aarch64"
name = "Example aarch64"
impact_targets = ["starry:aarch64"]
download_xtask_bin_artifact = true
command = "run aarch64"

[[check.suite]]
kind = "starry-qemu"
arch = "aarch64"
paths = ["{suite.as_posix()}", "{suite.as_posix()}/aarch64.config"]

[[check.suite]]
kind = "starry-qemu"
arch = "aarch64"

[[check]]
id = "check-riscv64"
name = "Example riscv64"
impact_targets = ["starry:riscv64"]
download_xtask_bin_artifact = true
command = "run riscv64"

[[check.suite]]
kind = "starry-qemu"
arch = "riscv64"
paths = ["{suite.as_posix()}", "{suite.as_posix()}/riscv64.config"]
''',
                encoding="utf-8",
            )
            checks = ci_plan.load_catalog((static, manifest))

            def impact_for(paths: tuple[str, ...], *, mixed: bool) -> Any:
                return ci_plan.CiImpact(
                    full=False,
                    reason="fixture",
                    changed_paths=paths,
                    test_suite_paths=paths,
                    exclusive=not mixed,
                    input_selections=("starry:qemu:aarch64",) if mixed else (),
                )

            def plan(
                paths: tuple[str, ...],
                *,
                mixed: bool = False,
                catalog: list[dict[str, Any]] | None = None,
            ) -> dict:
                return ci_plan._build_main_plan(
                    checks if catalog is None else catalog,
                    ci_plan.replace(
                        self.upstream,
                        impact=impact_for(paths, mixed=mixed),
                    ),
                )

            shared_path = (suite / "shared/run.sh").as_posix()
            shared = plan((shared_path,))
            rows = main_test_rows(shared)
            self.assertCountEqual(
                [row["command"] for row in rows],
                ["run aarch64", "run riscv64"],
            )
            self.assertTrue(all(row["download_xtask_bin_artifact"] for row in rows))
            producer, = shared["static_matrix"]["include"]
            self.assertEqual(producer["id"], "producer")
            self.assertTrue(producer["upload_xtask_bin_artifact"])

            arch_only = main_test_rows(plan(((suite / "aarch64.config").as_posix(),)))
            self.assertEqual([row["command"] for row in arch_only], ["run aarch64"])

            mixed_rows = main_test_rows(
                plan(
                    (shared_path, (runtime / "qemu-aarch64.toml").as_posix()),
                    mixed=True,
                )
            )
            self.assertCountEqual(
                [row["command"] for row in mixed_rows],
                [
                    "run aarch64",
                    "run riscv64",
                    "cargo xtask starry test qemu --arch aarch64 --test-case runtime",
                ],
            )
            precise, = [row for row in mixed_rows if "template_id" in row]
            self.assertFalse(precise["download_xtask_bin_artifact"])

            unavailable = [
                {**check, "events": ["schedule"]}
                if check["id"] == "producer"
                else check
                for check in checks
            ]
            with self.assertRaisesRegex(
                ci_plan.PlanError, "requires unavailable xtask artifact"
            ):
                plan((shared_path,), catalog=unavailable)

    def test_pure_test_suite_change_runs_only_the_exact_registered_case(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            base_ref="dev",
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=("test-suit/starryos/qemu/system/qemu-aarch64.toml",),
                test_suite_paths=("test-suit/starryos/qemu/system/qemu-aarch64.toml",),
                exclusive=True,
            ),
        )

        plan = ci_plan.build_main_plan(context)

        self.assertFalse(plan["static_required"])
        self.assertEqual(plan["static_matrix"]["include"], [])
        self.assertFalse(plan["workspace_required"])
        self.assertFalse(plan["arceos_required"])
        self.assertTrue(plan["starry_required"])
        self.assertFalse(plan["axvisor_required"])
        self.assertEqual(
            [row["name"] for row in plan["starry_matrix"]["include"]],
            ["QEMU aarch64 · qemu/system"],
        )
        self.assertEqual(
            plan["starry_matrix"]["include"][0]["command"],
            "cargo xtask starry test qemu --arch aarch64 --test-case qemu/system",
        )

    def test_ivshmem_mix_fixture_change_selects_leaf_case(self) -> None:
        path = "test-suit/axvisor/qemu/aarch64/ivshmem-mix/tests/ivshmem-mix.toml"
        impact = ci_impact.analyze_changed_paths(
            ci_plan.WORKSPACE_ROOT,
            [Path(path)],
            {},
        )
        self.assertTrue(impact.exclusive)
        self.assertEqual(impact.test_suite_paths, (path,))

        plan = ci_plan.build_main_plan(ci_plan.replace(self.upstream, impact=impact))
        rows = plan["axvisor_matrix"]["include"]

        self.assertEqual(len(rows), 1)
        self.assertFalse(plan["static_required"])
        self.assertEqual(
            rows[0]["template_id"],
            "test-axvisor-aarch64-qemu-http-ivshmem",
        )
        self.assertEqual(
            rows[0]["command"],
            "cargo xtask axvisor test qemu --arch aarch64 "
            "--test-case qemu/aarch64/ivshmem-mix/ivshmem-mix",
        )

    def test_pure_board_suite_change_runs_only_the_exact_board_case(self) -> None:
        path = (
            "test-suit/starryos/board-orangepi-5-plus/"
            "native-hardware-smoke/board-orangepi-5-plus.toml"
        )
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            base_ref="dev",
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(path,),
                test_suite_paths=(path,),
                exclusive=True,
            ),
        )

        plan = ci_plan.build_main_plan(context)

        self.assertFalse(plan["static_required"])
        self.assertEqual(
            [row["name"] for row in plan["axvisor_matrix"]["include"]],
            ["Board OrangePi 5 Plus · native-hardware-smoke"],
        )
        self.assertEqual(
            plan["axvisor_matrix"]["include"][0]["command"],
            "cargo xtask starry test board --test-case native-hardware-smoke "
            "--board orangepi-5-plus",
        )

    def test_starry_board_build_change_groups_cases_by_build_config(self) -> None:
        path = (
            "test-suit/starryos/board-orangepi-5-plus/"
            "build-aarch64-unknown-none-softfloat.toml"
        )
        selections = ci_plan.resolve_suite_selections(
            ci_plan.WORKSPACE_ROOT,
            ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
            [path],
        )

        self.assertEqual(len(selections), 1)
        self.assertEqual(
            selections[0].command,
            "cargo xtask starry test board --test-case "
            "exec-cache,native-hardware-smoke,native-network-smoke,pwm-sysfs,"
            "rknpu-resources --board orangepi-5-plus",
        )

    def test_sg2002_board_build_change_groups_all_feature_cases(self) -> None:
        path = (
            "test-suit/starryos/board-aka-00-sg2002/"
            "build-riscv64gc-unknown-none-elf.toml"
        )
        selections = ci_plan.resolve_suite_selections(
            ci_plan.WORKSPACE_ROOT,
            ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
            [path],
        )

        self.assertEqual(len(selections), 1)
        self.assertEqual(
            selections[0].command,
            "cargo xtask starry test board --test-case "
            "boot,tennis-yolo,usb2-lsusb,vdec,wifi-network-smoke "
            "--board aka-00-sg2002",
        )

    def test_starry_board_case_changes_share_one_incremental_build_row(self) -> None:
        paths = [
            "test-suit/starryos/board-orangepi-5-plus/exec-cache/"
            "board-orangepi-5-plus.toml",
            "test-suit/starryos/board-orangepi-5-plus/native-network-smoke/"
            "board-orangepi-5-plus.toml",
        ]
        selections = ci_plan.resolve_suite_selections(
            ci_plan.WORKSPACE_ROOT,
            ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
            paths,
        )

        self.assertEqual(len(selections), 1)
        self.assertEqual(
            selections[0].command,
            "cargo xtask starry test board --test-case exec-cache,native-network-smoke "
            "--board orangepi-5-plus",
        )

    def test_axvisor_board_build_change_groups_cases_by_build_config(self) -> None:
        suite_trees = (
            "apps/axvisor/normal",
            "test-suit/axvisor",
            "benchmarks/axvisor",
        )
        for suite_tree, independent in itertools.product(suite_trees, (False, True)):
            with (
                self.subTest(suite_tree=suite_tree, independent=independent),
                tempfile.TemporaryDirectory() as temp_dir,
            ):
                root = Path(temp_dir)
                suite_root = root / suite_tree / "board-demo"
                (suite_root / "smoke").mkdir(parents=True)
                (suite_root / "ping").mkdir(parents=True)
                build_dir = suite_root / "ping" if independent else suite_root
                build_config = build_dir / "build-aarch64-unknown-none-softfloat.toml"
                build_config.write_text("target = 'aarch64-unknown-none-softfloat'\n")
                (suite_root / "smoke/board-demo.toml").write_text("\n")
                (suite_root / "ping/board-demo.toml").write_text("\n")
                app_case = suite_tree.startswith("apps/")
                selector = ("board-demo/ping" if independent else "board-demo/ping,board-demo/smoke") if app_case else ("board-demo/ping" if independent else "ping,smoke")
                checks = [
                    {
                        "id": "axvisor-board-demo",
                        "name": "Board Demo · Suites",
                        "suite": [{
                            "kind": "axvisor-board",
                            "board": "demo",
                            "cases": selector.split(","),
                        }],
                    }
                ]

                ci_plan.validate_suite_catalog(root, checks)
                selections = ci_plan.resolve_suite_selections(
                    root,
                    checks,
                    [build_config.relative_to(root).as_posix()],
                )

                self.assertEqual(len(selections), 1)
                self.assertEqual(
                    selections[0].command,
                    ("cargo xtask axvisor app board --group normal --app " if app_case else
                     "cargo xtask axvisor test board --test-case ")
                    + f"{selector} --board demo",
                )

    def test_generic_driver_suite_routes_source_and_rejects_missing_cases(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            case = root / "test-suit/arceos/drivers/packet-link"
            (case / "src").mkdir(parents=True)
            (case / "build-x86_64-unknown-none.toml").write_text("features = []\n")
            (case / "qemu-x86_64.toml").write_text("args = []\n")
            second_case = root / "test-suit/arceos/drivers/packet-datagram"
            (second_case / "src").mkdir(parents=True)
            (second_case / "build-x86_64-unknown-none.toml").write_text(
                "features = []\n"
            )
            (second_case / "qemu-x86_64.toml").write_text("args = []\n")
            source = "test-suit/arceos/drivers/packet-link/src/main.rs"
            (root / source).write_text("fn main() {}\n")
            second_source = "test-suit/arceos/drivers/packet-datagram/src/main.rs"
            (root / second_source).write_text("fn main() {}\n")
            registration = {"kind": "arceos-qemu", "arch": "x86_64", "group": "drivers"}
            checks = [{"id": "driver-suite", "name": "drivers", "suite": [registration]}]

            ci_plan._validate_suite_registrations([registration], "synthetic")
            with self.assertRaisesRegex(ci_plan.PlanError, "unsupported"):
                ci_plan._validate_suite_registrations(
                    [{**registration, "group": []}], "synthetic"
                )
            ci_plan.validate_suite_catalog(root, checks)
            selections = ci_plan.resolve_suite_selections(
                root, checks, [source, second_source]
            )
            self.assertEqual(
                {selection.source_path for selection in selections},
                {source, second_source},
            )
            self.assertEqual(len({selection.row_id for selection in selections}), 2)
            selection = next(
                selection for selection in selections if selection.source_path == source
            )
            self.assertEqual(selection.template_id, "driver-suite")
            self.assertEqual(
                selection.command,
                "cargo xtask arceos test qemu --arch x86_64 "
                "--test-group drivers --test-case packet-link",
            )
            registration["cases"] = ["missing-endpoint"]
            with self.assertRaisesRegex(ci_plan.SuiteRouteError, "missing"):
                ci_plan.validate_suite_catalog(root, checks)

    def test_cpu_vmx_suite_routes_to_the_registered_cpu_case(self) -> None:
        path = "test-suit/arceos/cpu/normal/configs/x86_64/x86-vmx/qemu.toml"
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            base_ref="dev",
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(path,),
                test_suite_paths=(path,),
                exclusive=True,
            ),
        )
        plan = ci_plan.build_main_plan(context)
        rows = plan["arceos_matrix"]["include"]
        self.assertEqual(len(rows), 1)
        self.assertIn("intel", rows[0]["runs_on"])
        self.assertEqual(
            rows[0]["command"],
            "cargo xtask arceos test qemu --arch x86_64 "
            "--test-group cpu --test-case x86-vmx",
        )

    def test_board_suite_changes_share_one_build_configuration_row(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            wrapper = root / "test-suit/starryos/board-demo"
            (wrapper / "build-aarch64-unknown-none-softfloat.toml").parent.mkdir(
                parents=True
            )
            (wrapper / "build-aarch64-unknown-none-softfloat.toml").write_text(
                "features = []\n"
            )
            first = wrapper / "first/board-demo.toml"
            second = wrapper / "second/board-demo.toml"
            first.parent.mkdir()
            second.parent.mkdir()
            first.write_text("board = 'demo'\n")
            second.write_text("board = 'demo'\n")
            registration = {"kind": "starry-board", "board": "demo"}
            checks = [{"id": "board-suite", "name": "Board demo", "suite": [registration]}]
            ci_plan.validate_suite_catalog(root, checks)

            sources = [
                first.relative_to(root).as_posix(),
                second.relative_to(root).as_posix(),
            ]
            selections = ci_plan.resolve_suite_selections(root, checks, sources)

            self.assertEqual(len(selections), 1)
            self.assertEqual(selections[0].template_id, "board-suite")
            self.assertIn("first,second", selections[0].command)

    def test_unregistered_test_suite_fails_planning(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(
                    "test-suit/starryos/generated-suite/config.toml",
                ),
                test_suite_paths=(
                    "test-suit/starryos/generated-suite/config.toml",
                ),
                exclusive=True,
            ),
        )

        with self.assertRaisesRegex(ci_plan.PlanError, "not registered"):
            ci_plan.build_main_plan(context)

    def test_manual_axvisor_app_paths_do_not_require_ci_registration(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            group = Path("apps/axvisor/normal")
            manual_app = group / "manual-demo"
            marker = manual_app / "ci.toml"
            case = manual_app / "functional/board-example.toml"
            build = case.with_name("build-aarch64-unknown-none-softfloat.toml")
            shared_config = manual_app / "configs/guest.toml"
            for path in (marker, case, build, shared_config):
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text("", encoding="utf-8")
            (root / marker).write_text('mode = "manual"\n', encoding="utf-8")

            self.assertEqual(
                ci_plan.resolve_suite_selections(
                    root, [], [path.as_posix() for path in (marker, case, shared_config)],
                ),
                [],
            )
            with self.assertRaisesRegex(ci_plan.SuiteRouteError, "not registered in CI"):
                ci_plan.resolve_suite_selections(
                    root, [], [(group / "unregistered-demo/config.toml").as_posix()],
                )

            checks = [{
                "id": "registered-demo",
                "name": "Board example",
                "suite": [{
                    "kind": "axvisor-board",
                    "board": "example",
                    "cases": ["manual-demo/functional"],
                }],
            }]
            selections = ci_plan.resolve_suite_selections(root, checks, [case.as_posix()])
            self.assertEqual([selection.template_id for selection in selections], ["registered-demo"])

    def test_unsupported_test_group_fails_planning(self) -> None:
        with self.assertRaisesRegex(
            ci_plan.PlanError,
            "unsupported group 'Future OS'",
        ):
            ci_plan._build_test_group_outputs(
                [{"id": "future-os-check", "group": "Future OS"}]
            )

    def test_manifest_rejects_unsupported_test_group(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            manifest = Path(temp_dir) / "future-os.toml"
            manifest.write_text(
                """\
schema_version = 3
phase = "test"
group = "Future OS"

[[check]]
id = "future-os-check"
name = "Future OS check"
command = "true"
""",
                encoding="utf-8",
            )

            with self.assertRaisesRegex(
                ci_plan.PlanError,
                "unsupported test group 'Future OS'",
            ):
                ci_plan._load_manifest(manifest)

    def test_suite_plus_os_wide_crate_uses_the_broader_os_checks(self) -> None:
        # The suite path is deliberately synthetic: because the OS-wide crate
        # impact already covers Starry, planner routing must not depend on a
        # particular registered case being present.
        path = "test-suit/starryos/qemu/generated-suite/config.toml"
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(path, "components/shared/src/lib.rs"),
                changed_packages=("shared",),
                affected_packages=("shared", "starryos"),
                affected_oses=("starry",),
                test_suite_paths=(path,),
                targets=tuple(
                    f"starry:{arch}"
                    for arch in ci_plan.ARCH_TARGETS
                ),
            ),
        )

        plan = ci_plan.build_main_plan(context)
        rows = self.assert_unique_ids(main_test_rows(plan))

        self.assertTrue(plan["static_required"])
        self.assert_selects_full_group(rows, "Starry")
        self.assertFalse(any(check_id.startswith("suite-") for check_id in rows))

    def test_unmatched_known_os_input_falls_back_to_that_os(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=("os/StarryOS/configs/board/future-board-board.toml",),
                input_selections=("starry:board:future-board",),
            ),
        )

        plan = ci_plan.build_main_plan(context)
        rows = self.assert_unique_ids(main_test_rows(plan))

        self.assert_selects_full_group(rows, "Starry")
        self.assertTrue(any(row["group"] == "AxVisor" for row in rows.values()))
        self.assertEqual(plan["arceos_matrix"]["include"], [])

    def test_precise_board_input_does_not_select_same_os_qemu(self) -> None:
        catalog = ci_plan.load_catalog(ci_plan.MAIN_MANIFESTS)
        board_check = next(
            check
            for check in catalog
            if any(
                registration["kind"].endswith("-board")
                for registration in check.get("suite", ())
            )
        )
        board_registration = next(
            registration
            for registration in board_check["suite"]
            if registration["kind"].endswith("-board")
        )
        os_name = board_registration["kind"].partition("-")[0]
        board = board_registration["board"]
        qemu_ids = {
            check["id"]
            for check in catalog
            if any(
                registration["kind"] == f"{os_name}-qemu"
                for registration in check.get("suite", ())
            )
        }
        self.assertTrue(qemu_ids)

        context = ci_plan.replace(
            self.upstream,
            impact=ci_plan.CiImpact(
                full=False,
                reason="precise board input fixture",
                changed_paths=(),
                input_selections=(f"{os_name}:board:{board}",),
            ),
        )
        rows = self.assert_unique_ids(main_test_rows(ci_plan.build_main_plan(context)))

        self.assertIn(board_check["id"], rows)
        self.assertTrue(qemu_ids.isdisjoint(rows))

    def test_pci_memory_guest_input_selects_axvisor_qemu_check(self) -> None:
        guest_path = Path("apps/arceos/pci-memory-test/src/main.rs")
        impact = analyze_changed_paths(
            ci_plan.WORKSPACE_ROOT,
            [guest_path],
            {},
        )

        pci_checks = [
            check
            for check in ci_plan.load_catalog(ci_plan.MAIN_MANIFESTS)
            if "qemu/aarch64/pci-memory-test" in check["command"]
            and any(
                registration["kind"] == "axvisor-qemu"
                and registration.get("arch") == "aarch64"
                and "qemu/aarch64/pci-memory-test" in registration.get("cases", ())
                for registration in check.get("suite", ())
            )
        ]
        self.assertTrue(pci_checks)
        context = ci_plan.replace(self.upstream, impact=impact)
        rows = self.assert_unique_ids(
            main_test_rows(ci_plan.build_main_plan(context))
        )

        for check in pci_checks:
            with self.subTest(check=check["id"]):
                self.assertIn(check["id"], rows)
                self.assertEqual(rows[check["id"]]["group"], "AxVisor")
                self.assertIn(
                    "qemu/aarch64/pci-memory-test", rows[check["id"]]["command"]
                )

    def test_dualguest_robot_board_is_scheduled_in_main_only(self) -> None:
        rows = self.assert_unique_ids(
            ci_plan.build_main_plan(self.upstream)["axvisor_matrix"]["include"]
        )
        self.assertIn("test-orangepi-5-plus-dualguest-robot", rows)
        self.assertEqual(
            rows["test-orangepi-5-plus-dualguest-robot"]["resource_group"],
            "orangepi-5-plus-robot-uart6",
        )
        nightly_rows = self.assert_unique_ids(
            ci_plan.build_axvisor_nightly_plan(
                ci_plan.replace(self.upstream, event_name="schedule")
            )["axvisor_matrix"]["include"]
        )
        self.assertNotIn("test-orangepi-5-plus-dualguest-robot", nightly_rows)
        self.assertNotIn(
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-benchmark",
            nightly_rows,
        )
        benchmark_rows = self.assert_unique_ids(
            ci_plan.build_benchmarks_plan(
                ci_plan.replace(self.upstream, event_name="schedule")
            )["axvisor_performance_matrix"]["include"]
        )
        self.assertNotIn("test-orangepi-5-plus-dualguest-robot", benchmark_rows)
        self.assertIn(
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-benchmark",
            benchmark_rows,
        )

    def test_ovmf_guest_markers_remain_anchored_in_the_actual_check_definitions(self) -> None:
        root = MODULE_PATH.parents[2] / "test-suit/axvisor/qemu/x86_64"
        marker = "AXVISOR_X86_OVMF_ACPI_PASSED"
        for backend in ("vmx", "svm"):
            config_path = root / backend / "functional" / "ovmf-acpi" / ("qemu-x86_64-vmx.toml" if backend == "vmx" else "qemu-x86_64.toml")
            config = tomllib.loads(config_path.read_text())
            steps = config["shell_check_steps"]
            patterns = [pattern for step in steps for pattern in step.get("success_regex", [])]
            self.assertTrue(patterns)
            for output in (f"error: {marker} was not observed\n", f"{marker} failed\n"):
                self.assertFalse(any(re.search(pattern, output) for pattern in patterns))
            self.assertTrue(any(re.search(pattern, marker + "\r\n") for pattern in patterns))

    def test_dualguest_robot_board_markers_cannot_match_command_echo(self) -> None:
        root = MODULE_PATH.parents[2]
        configs = (
            root
            / "test-suit/axvisor/board/orangepi-5-plus/robot/dual-linux-zephyr"
            / "board-orangepi-5-plus-dualguest-robot.toml",
            root
            / "test-suit/axvisor/board/orangepi-5-plus/robot/dual-starry-zephyr"
            / "board-orangepi-5-plus-dualguest-robot.toml",
        )

        for path in configs:
            with self.subTest(config=path):
                config = tomllib.loads(path.read_text())
                self.assertEqual(
                    config["board_type"], "OrangePi-5-Plus-Robot-UART6"
                )
                step = config["shell_check_steps"][-1]
                for pattern in step["success_regex"] + step["fail_regex"]:
                    self.assertIsNone(re.search(pattern, step["shell_cmd"]))
                guest = "linux-zephyr" if "dual-linux" in str(path) else "starry-zephyr"
                self.assertTrue(any(re.search(pattern, f"DUAL_PICK_CI_PASS guest={guest}\n")
                                    for pattern in step["success_regex"]))
                self.assertTrue(any(re.search(pattern, f"DUAL_PICK_CI_FAIL guest={guest} status=1\n")
                                    for pattern in step["fail_regex"]))

    def test_ivshmem_board_requires_complete_guest_results(self) -> None:
        case_dir = (
            MODULE_PATH.parents[2]
            / "benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark"
        )
        config = tomllib.loads(
            (case_dir / "board-orangepi-5-plus-ivshmem-benchmark.toml").read_text()
        )
        (
            linux,
            prepare,
            detach_prepare,
            start_zephyr,
            attach_linux,
            mode,
            *case_steps,
            complete,
            exit_linux,
            zephyr,
            exit_zephyr,
        ) = config["shell_check_steps"]
        self.assertIn("axvisor.vm_start=1", config["cmdline"])
        self.assertIn("axvisor.vm_prepare=2", config["cmdline"])
        self.assertNotIn("axvisor.vm_start=1,2", config["cmdline"])
        self.assertEqual(linux["shell_cmd"], "vm console 1")
        self.assertEqual(linux["success_regex"], [r"Attached VM\[1\] console"])
        self.assertEqual(prepare["shell_prefix"], "orangepi@orangepi5plus:~")
        self.assertIn("uname -r", prepare["shell_cmd"])
        self.assertIn("6.1.99", prepare["shell_cmd"])
        self.assertIn("/guest/ivshmem/benchmark/linux/ivshmem.ko", prepare["shell_cmd"])
        self.assertIn("sudo -n /usr/sbin/insmod", prepare["shell_cmd"])
        self.assertIn("/dev/tgos-ivshmem-*", prepare["shell_cmd"])
        self.assertEqual(detach_prepare["shell_cmd"], "\u0018h")
        self.assertEqual(start_zephyr["shell_cmd"], "vm start 2")
        self.assertEqual(attach_linux["shell_cmd"], "vm console 1")
        self.assertNotIn("success_regex", attach_linux)
        self.assertEqual(mode["shell_prefix"], "Attached VM[1] console")
        self.assertIn(
            "/guest/ivshmem/benchmark/linux/ivshmem-linux-bench",
            mode["shell_cmd"],
        )
        self.assertIn(r"elif printf '\n' && sudo -n", mode["shell_cmd"])
        self.assertIn("sudo -n", mode["shell_cmd"])
        self.assertIn("printf", mode["shell_cmd"])
        self.assertIn("%s", mode["shell_cmd"])
        self.assertNotIn(
            "IVSHMEM_LINUX_INIT BENCHMARK_EXIT=0 stable=idle",
            mode["shell_cmd"],
        )
        self.assertEqual(
            exit_linux["shell_prefix"], "IVSHMEM_LINUX_INIT BENCHMARK_EXIT=0 stable=idle"
        )
        self.assertEqual(zephyr["shell_cmd"], "vm console 2")
        self.assertEqual(
            exit_zephyr["shell_prefix"],
            "IVSHMEM Zephyr benchmark echo pass bytes=1232076800 chunks=400 mode=roundtrip",
        )
        for step in (*case_steps, complete):
            self.assertNotIn("shell_cmd", step)
            self.assertNotIn("timeout", step)

        for step in config["shell_check_steps"]:
            command = step.get("shell_cmd", "")
            for pattern in step.get("success_regex", []) + step.get("fail_regex", []):
                self.assertIsNone(re.search(pattern, command))
        for command in (prepare["shell_cmd"], mode["shell_cmd"]):
            for pattern in config["fail_regex"]:
                self.assertIsNone(re.search(pattern, command))

        (mode_pattern,) = mode["success_regex"]
        self.assertRegex("AXVISOR_IVSHMEM_BENCH_MODE=roundtrip\n", mode_pattern)
        for step, size in zip(case_steps, (262144, 524288, 1048576, 10485760), strict=True):
            (pattern,) = step["success_regex"]
            line = (
                "[VM 1] [test_output] average sendBandwidth = 1000.23 MB/s, "
                "average receiveBandwidth = 1500.34 MB/s, "
                f"testTime = 100, datasize = {size}\r\n"
            )
            self.assertRegex(line, pattern)
            self.assertNotRegex(line.replace("testTime = 100", "testTime = 99"), pattern)
            self.assertNotRegex(line.replace(f"{size}\r", f"{size}0\r"), pattern)
            self.assertNotRegex(line.replace("[VM 1]", "[VM 2]"), pattern)

        marker = (
            "AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=roundtrip cases=4 testTime=100 "
            "sent_bytes=1232076800 received_bytes=1232076800 verified_chunks=400"
        )
        (pattern,) = complete["success_regex"]
        for prefix in ("", "[VM 1] "):
            line = prefix + marker + "\r\n"
            self.assertRegex(line, pattern)
        for line in (
            "echo " + marker,
            marker.replace("verified_chunks=400", "verified_chunks=399"),
            marker.replace("received_bytes=1232076800", "received_bytes=1232076799"),
            "[VM 2] " + marker,
            "AXVISOR_IVSHMEM_BENCH_RESULT=PASS cases=4 testTime=100 "
            "bytes=1232076800 chunks=400",
        ):
            self.assertNotRegex(line + "\n", pattern)

        for line in (
            "Kernel panic - not syncing",
            "IVSHMEM_LINUX_PREPARE_FAIL reason=release-mismatch",
            "[VM 1] IVSHMEM_LINUX_INIT FAIL reason=benchmark-exit",
            "IVSHMEM_LINUX_INIT FAIL reason=program-missing\n",
            "[VM 1] IVSHMEM_LINUX_INIT FAIL reason=benchmark-exit status=1\r\n",
            "AXVISOR_IVSHMEM_BENCH_FAIL reason=timeout case=0 iteration=0",
            "[VM 2] AXVISOR_IVSHMEM_BENCH_RESULT=FAIL reason=payload",
        ):
            self.assertTrue(any(re.search(pattern, line) for pattern in config["fail_regex"]), line)
        for line in (
            "IVSHMEM_LINUX_INIT FAIL reason=benchmark-exit status=not-a-number\n",
            "echo IVSHMEM_LINUX_INIT FAIL reason=benchmark-exit status=1\n",
        ):
            self.assertFalse(any(re.search(pattern, line) for pattern in config["fail_regex"]), line)

    def test_single_client_robot_check_routing(self) -> None:
        root = MODULE_PATH.parents[2]
        real_starry = (
            root
            / "test-suit/starryos/board-orangepi-5-plus/robot-flow"
            / "board-orangepi-5-plus-robot-real.toml"
        )
        real_axvisor_starry = (
            root
            / "test-suit/axvisor/board/orangepi-5-plus/robot-real-starry/smoke"
            / "board-orangepi-5-plus-robot-real-starry.toml"
        )
        real_axvisor_linux = (
            root
            / "test-suit/axvisor/board/orangepi-5-plus/robot-real-linux/smoke"
            / "board-orangepi-5-plus-robot-real-linux.toml"
        )

        main = ci_plan.build_main_plan(self.upstream)
        starry_rows = self.assert_unique_ids(main["starry_matrix"]["include"])
        axvisor_rows = self.assert_unique_ids(main["axvisor_matrix"]["include"])
        nightly_rows = self.assert_unique_ids(
            ci_plan.build_axvisor_nightly_plan(
                ci_plan.replace(self.upstream, event_name="schedule")
            )["axvisor_matrix"]["include"]
        )

        # Each physical configuration has its own execution boundary: an
        # earlier failed boot must not prevent another guest from being tried.
        selections = ci_plan.resolve_suite_selections(
            root,
            ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS),
            [str(path.relative_to(root)) for path in (
                real_starry, real_axvisor_starry, real_axvisor_linux
            )],
        )
        owner_ids = {selection.template_id for selection in selections}
        self.assertEqual(len(owner_ids), len(selections))
        self.assertEqual(len(selections), 3)
        promoted = "test-orangepi-5-plus-robot-real-axvisor-starryos"
        for selection in selections:
            check_id = selection.template_id
            self.assertNotIn(check_id, starry_rows)
            if check_id == promoted:
                self.assertNotIn(check_id, nightly_rows)
                row = axvisor_rows[check_id]
            else:
                self.assertNotIn(check_id, axvisor_rows)
                row = nightly_rows[check_id]
            self.assertEqual(row["resource_group"], "orangepi-5-plus-robot-uart6")
            command = row["command"]
            self.assertEqual(command.count("cargo xtask"), 1)
            self.assertEqual(command.count("--board "), 1)

        catalog = {
            check["id"]: check
            for check in ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS)
        }
        robot_check = catalog["test-orangepi-5-plus-robot-axvisor-guests"]
        registered_guest_boards = {
            suite["board"]
            for suite in robot_check["suite"]
            if suite.get("kind") == "axvisor-board"
        }
        self.assertEqual(
            registered_guest_boards,
            {"orangepi-5-plus-robot-starry", "orangepi-5-plus-robot-linux"},
        )

    def test_fork_repository_filters_owner_checks_and_falls_back_from_qcs(
        self,
    ) -> None:
        context = ci_plan.PlanContext(
            repository="contributor/tgoskits",
            repository_owner="contributor",
            event_name="push",
        )
        plan = ci_plan.build_main_plan(context)
        static_rows = self.assert_unique_ids(plan["static_matrix"]["include"])
        test_rows = self.assert_unique_ids(main_test_rows(plan))

        self.assertTrue(test_rows)
        self.assertTrue(any(row["group"] == "Workspace" for row in test_rows.values()))
        self.assertFalse(any("board" in row["runs_on"] for row in test_rows.values()))
        self.assertTrue(
            all(
                row["runs_on"] == ["ubuntu-latest"]
                for row in (*static_rows.values(), *test_rows.values())
            )
        )
        self.assertTrue(any(row["container_image"].startswith("ghcr.io/contributor/") for row in static_rows.values()))
        self.assertTrue(any(row["download_xtask_bin_artifact"] for row in test_rows.values()))

    def test_fork_pull_request_keeps_only_secret_free_board_runners(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="contributor/tgoskits",
            base_ref="dev",
        )

        plan = ci_plan.build_main_plan(context)
        rows = self.assert_unique_ids(
            plan["static_matrix"]["include"] + main_test_rows(plan)
        )

        catalog = ci_plan.load_catalog(ci_plan.MAIN_MANIFESTS)
        expected_board_ids = {
            check["id"]
            for check in catalog
            if check["runner"] == "board" and not check.get("wifi_secrets", False)
        }
        self_hosted_rows = {
            check_id: row
            for check_id, row in rows.items()
            if "self-hosted" in row["runs_on"]
        }
        self.assertTrue(expected_board_ids)
        self.assertEqual(set(self_hosted_rows), expected_board_ids)
        self.assertTrue(
            all(row["allow_fork_pull_request"] for row in self_hosted_rows.values())
        )
        self.assertTrue(all(not row["wifi_secrets"] for row in rows.values()))
        self.assertTrue(
            any(row["runs_on"] == ["ubuntu-latest"] for row in rows.values())
        )

        workspace_root = MODULE_PATH.parents[2]
        catalog = ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS)
        board_path = None
        for candidate in sorted(
            (workspace_root / "test-suit").glob("**/board-*/*/*.toml")
        ):
            relative = candidate.relative_to(workspace_root).as_posix()
            try:
                selections = ci_plan.resolve_suite_selections(
                    workspace_root, catalog, [relative]
                )
            except ci_plan.SuiteRouteError:
                continue
            if any(
                check.get("wifi_secrets", False)
                for check in catalog
                if check["id"] in {selection.template_id for selection in selections}
            ):
                continue
            board_path = relative
            break
        self.assertIsNotNone(board_path)
        board_only = ci_plan.replace(
            context,
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(board_path,),
                test_suite_paths=(board_path,),
                exclusive=True,
            ),
        )
        board_plan = ci_plan.build_main_plan(board_only)
        board_rows = board_plan["static_matrix"]["include"] + main_test_rows(
            board_plan
        )
        self.assertTrue(board_rows)
        self.assertTrue(
            all("board" in row["runs_on"] for row in board_rows)
        )

    def test_same_repository_pull_request_keeps_self_hosted_runners(self) -> None:
        plan = ci_plan.build_main_plan(self.upstream)
        rows = self.assert_unique_ids(
            plan["static_matrix"]["include"] + main_test_rows(plan)
        )

        self.assertTrue(any("self-hosted" in row["runs_on"] for row in rows.values()))

    def test_runner_policy_preserves_fork_and_profile_boundaries(self) -> None:
        common = {
            "name": "Synthetic check",
            "group": "Workspace",
            "command": "true",
            "environment": "host",
            "source": "fixture.toml",
        }
        checks = [
            dict(common, id="static", phase="static", runs_on=["ubuntu-latest"]),
            dict(common, id="hosted", phase="test", runs_on=["ubuntu-latest"]),
        ]
        board = dict(
            common,
            phase="test",
            runs_on=["self-hosted", "linux", "board"],
            required_owner="rcore-os",
        )
        checks.extend(
            (
                dict(board, id="board-opt-in", allow_fork_pull_request=True),
                dict(board, id="board-default"),
                dict(
                    board,
                    id="board-wifi",
                    allow_fork_pull_request=True,
                    wifi_secrets=True,
                ),
                dict(
                    common,
                    id="qcs-fallback",
                    phase="test",
                    runs_on=["self-hosted", "linux", "qcs"],
                    self_hosted_owner="rcore-os",
                    fallback_environment="base",
                ),
                dict(
                    board,
                    id="kvm",
                    runs_on=["self-hosted", "linux", "kvm"],
                ),
            )
        )
        fork_pr = ci_plan.replace(
            self.upstream, head_repository="contributor/tgoskits"
        )
        all_self_hosted = {
            "board-opt-in", "board-default", "board-wifi", "qcs-fallback", "kvm"
        }
        for context, expected in (
            (self.upstream, all_self_hosted),
            (fork_pr, {"board-opt-in"}),
            (ci_plan.replace(fork_pr, head_repository=""), set()),
            (
                ci_plan.replace(fork_pr, repository="rcore-os/another-project"),
                set(),
            ),
            (
                ci_plan.replace(fork_pr, repository_owner="contributor"),
                set(),
            ),
            (
                ci_plan.replace(
                    fork_pr,
                    repository="contributor/tgoskits",
                    repository_owner="contributor",
                ),
                set(),
            ),
            (
                ci_plan.replace(
                    fork_pr,
                    repository="contributor/tgoskits",
                    repository_owner="contributor",
                    event_name="push",
                ),
                set(),
            ),
        ):
            with self.subTest(context=context):
                rows = main_test_rows(ci_plan._build_main_plan(checks, context))
                self.assertEqual(
                    {row["id"] for row in rows if "self-hosted" in row["runs_on"]},
                    expected,
                )
                self.assertTrue(any(row["id"] == "hosted" for row in rows))
                if not expected or context == fork_pr:
                    fallback = next(row for row in rows if row["id"] == "qcs-fallback")
                    self.assertEqual(fallback["runs_on"], ["ubuntu-latest"])
                    self.assertTrue(fallback["download_xtask_bin_artifact"])

        disabled = [dict(check, allow_fork_pull_request=False) for check in checks]
        rows = main_test_rows(ci_plan._build_main_plan(disabled, fork_pr))
        self.assertTrue(all("self-hosted" not in row["runs_on"] for row in rows))

    def test_fork_pr_secret_exclusion_also_applies_to_exact_suites(self) -> None:
        path = "test-suit/starryos/board-aka-00-sg2002/boot/board-aka-00-sg2002.toml"
        context = ci_plan.replace(
            self.upstream,
            impact=ci_plan.CiImpact(
                full=False,
                reason="fixture",
                changed_paths=(path,),
                test_suite_paths=(path,),
                exclusive=True,
            ),
        )
        trusted_rows = main_test_rows(ci_plan.build_main_plan(context))
        self.assertTrue(trusted_rows)
        self.assertTrue(all(row["wifi_secrets"] for row in trusted_rows))
        for repository, owner, head in (
            ("rcore-os/tgoskits", "rcore-os", "contributor/tgoskits"),
            ("contributor/tgoskits", "contributor", "contributor/tgoskits"),
        ):
            with self.subTest(repository=repository):
                plan = ci_plan.build_main_plan(
                    ci_plan.replace(
                        context,
                        repository=repository,
                        repository_owner=owner,
                        head_repository=head,
                    )
                )
                self.assertEqual(main_test_rows(plan), [])
                self.assertTrue(plan["static_required"])

    def test_cli_reports_actual_runner_allocation_and_secret_exclusions(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            summary_file = Path(temp_dir) / "summary.md"
            outputs_file = Path(temp_dir) / "outputs"
            inherited_output = Path(temp_dir) / "inherited-output"
            result = subprocess.run(
                [
                    sys.executable, str(MODULE_PATH), "--mode", "main",
                    "--repository", "rcore-os/tgoskits",
                    "--repository-owner", "rcore-os",
                    "--event-name", "pull_request",
                    "--head-repository", "contributor/tgoskits",
                    "--base-ref", "dev", "--since-ref", "invalid-fixture-ref",
                    "--summary-file", str(summary_file),
                    "--output-file", str(outputs_file),
                ],
                env={**os.environ, "GITHUB_OUTPUT": str(inherited_output)},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            outputs = dict(
                (name, json.loads(value))
                for line in outputs_file.read_text(encoding="utf-8").splitlines()
                for name, _, value in (line.partition("="),)
            )
            self.assertFalse(inherited_output.exists())
            rows = main_test_rows(outputs)
            self_hosted_rows = [row for row in rows if "self-hosted" in row["runs_on"]]
            self.assertTrue(self_hosted_rows)
            summary = summary_file.read_text(encoding="utf-8")
            self.assertIn(f"Self-hosted checks selected: {len(self_hosted_rows)}", summary)
            for row in self_hosted_rows:
                self.assertIn(f"`{row['id']}`: `self-hosted, linux, board`", summary)
            for check in ci_plan.load_catalog(ci_plan.MAIN_MANIFESTS):
                if check.get("wifi_secrets", False):
                    self.assertIn(
                        f"`{check['id']}`: Wi-Fi repository secrets are unavailable",
                        summary,
                    )

    def test_runner_profile_fork_opt_in_requires_board_and_owner(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            manifest = Path(temp_dir) / "runners.toml"
            for flag, labels, owner, error in (
                ("true", ["self-hosted", "linux", "board"], "rcore-os", None),
                ('"true"', ["self-hosted", "board"], "rcore-os", "must be boolean"),
                ("true", ["ubuntu-latest", "board"], "rcore-os", "requires a self-hosted board"),
                ("true", ["self-hosted", "qcs"], "rcore-os", "requires a self-hosted board"),
                ("true", ["self-hosted", "board"], None, "required_owner"),
            ):
                with self.subTest(flag=flag, labels=labels, owner=owner):
                    owner_line = f'required_owner = "{owner}"' if owner else ""
                    manifest.write_text(
                        'schema_version = 3\n'
                        '[profile.ubuntu-base]\nruns_on = ["ubuntu-latest"]\nenvironment = "base"\n'
                        '[profile.fixture]\n'
                        f'runs_on = {json.dumps(labels)}\nenvironment = "host"\n'
                        f'{owner_line}\nallow_fork_pull_request = {flag}\n',
                        encoding="utf-8",
                    )
                    if error:
                        with self.assertRaisesRegex(ci_runner_profiles.RunnerProfileError, error):
                            ci_runner_profiles.load_runner_profiles(manifest)
                    else:
                        ci_runner_profiles.load_runner_profiles(manifest)

    def test_board_checks_declare_a_resource_group_and_qemu_does_not(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )
        main_rows = main_test_rows(ci_plan.build_main_plan(context))
        nightly_rows = ci_plan.build_axvisor_nightly_plan(context)["axvisor_matrix"][
            "include"
        ]
        benchmark_plan = ci_plan.build_benchmarks_plan(context)
        benchmark_rows = (
            benchmark_plan["arceos_performance_matrix"]["include"]
            + benchmark_plan["axvisor_performance_matrix"]["include"]
            + benchmark_plan["starry_performance_matrix"]["include"]
            + benchmark_plan["starry_board_performance_matrix"]["include"]
        )
        catalog = {
            check["id"]: check
            for check in ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS)
        }
        declared_groups = {
            check["resource_group"]
            for check in catalog.values()
            if check.get("resource_group")
        }
        board_types = board_type_by_board_name()
        board_groups: dict[str, set[str]] = {}
        for row in (*main_rows, *nightly_rows, *benchmark_rows):
            check = catalog[row["id"]]
            boards = {
                registration["board"]
                for registration in check.get("suite", ())
                if "board" in registration
            }
            if boards:
                self.assertIn("board", row["runs_on"])
                for board in boards:
                    board_groups.setdefault(board, set()).add(
                        row["resource_group"]
                    )
                possible_groups = set.intersection(
                    *(
                        {
                            group
                            for group in declared_groups
                            # The suite name can identify a shared runner group
                            # even when the case leases a registered board alias.
                            if any(
                                name.lower() == group.lower()
                                or name.lower().startswith(f"{group.lower()}-")
                                for name in (board, board_types.get(board, board))
                            )
                        }
                        for board in boards
                    )
                )
                if possible_groups:
                    self.assertTrue(
                        row["resource_group"],
                        f"board checks must declare a resource group: {boards}",
                    )
                    self.assertIn(row["resource_group"], possible_groups)
                else:
                    self.assertEqual(row["resource_group"], "")
                self.assertEqual(
                    row["resource_group"], check.get("resource_group", "")
                )
            else:
                self.assertNotIn("board", row["runs_on"])
                self.assertEqual(row["resource_group"], "")

        for board, groups in board_groups.items():
            self.assertLessEqual(
                len(groups),
                1,
                f"one registered board must use one resource group: {board}",
            )

    def test_node_version_flows_into_matrix_and_defaults_to_empty(self) -> None:
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )
        catalog = {
            check["id"]: check
            for check in ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS)
        }
        rows = main_test_rows(ci_plan.build_main_plan(context))
        self.assertTrue(rows)
        for row in rows:
            self.assertEqual(
                row["node_version"], catalog[row["id"]].get("node_version", "")
            )
        declared = {check.get("node_version", "") for check in catalog.values()}
        self.assertIn("24", declared)
        self.assertIn("", declared)

    def test_manifest_rejects_invalid_node_version(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            manifest = Path(temp_dir) / "node.toml"
            manifest.write_text(
                """\
schema_version = 3
phase = "test"
group = "AxVisor"

[[check]]
id = "node-check"
name = "Node check"
command = "true"
node_version = "latest"
""",
                encoding="utf-8",
            )

            with self.assertRaisesRegex(
                ci_plan.PlanError,
                "node_version must be a Node version",
            ):
                ci_plan.load_catalog((manifest,))

    def test_event_and_boolean_input_select_checks_independently(self) -> None:
        check = {"events": ["schedule"], "enable_boolean_input": "run_optional"}
        for event, enabled, expected in (
            ("schedule", frozenset(), True),
            ("workflow_dispatch", frozenset(), False),
            ("workflow_dispatch", frozenset({"run_optional"}), True),
            ("workflow_dispatch", frozenset({"other_input"}), False),
        ):
            with self.subTest(event=event, enabled=enabled):
                context = ci_plan.PlanContext(
                    repository="example/project",
                    repository_owner="example",
                    event_name=event,
                    enabled_boolean_inputs=enabled,
                )
                self.assertEqual(ci_plan._is_enabled(check, context), expected)

    def test_suite_selection_uses_the_complete_pull_request_override(self) -> None:
        suite_command = "cargo xtask example test board --test-case synthetic-case"
        override = f"build-synthetic-guest --config synthetic-guest-build.toml && {suite_command}"
        template = {
            "id": "synthetic-board-check",
            "name": "Synthetic board check",
            "group": "AxVisor",
            "phase": "test",
            "runs_on": ["self-hosted", "linux", "board"],
            "environment": "host",
            "command": "run-synthetic-board-suite",
            "pull_request_command": override,
            "source": "synthetic.toml",
        }
        selection = ci_plan.SuiteSelection(
            template_id="synthetic-board-check",
            row_id="suite-synthetic-board-check-synthetic-case",
            leaf_name="Board · synthetic-case",
            command=suite_command,
            source_path="test-suit/axvisor/synthetic/board-synthetic.toml",
        )
        incremental = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            base_ref="dev",
            impact=ci_plan.CiImpact(
                full=False, reason="fixture", changed_paths=(selection.source_path,)
            ),
        )

        # The override replaces the row command completely: prerequisite and
        # board run are both intact, and the board run is not repeated.
        row = ci_plan._normalize_suite_selection(template, selection, incremental)
        self.assertEqual(row["command"], override)
        self.assertEqual(row["command"].count(suite_command), 1)

        # Anywhere the override does not apply the exact selection still runs.
        del template["pull_request_command"]
        for context in (
            ci_plan.replace(incremental, event_name="push"),
            ci_plan.replace(
                incremental,
                impact=ci_plan.CiImpact(
                    full=True, reason="fixture", changed_paths=(selection.source_path,)
                ),
            ),
            incremental,
        ):
            with self.subTest(event=context.event_name, full=context.impact.full):
                self.assertEqual(
                    ci_plan._normalize_suite_selection(template, selection, context)[
                        "command"
                    ],
                    selection.command,
                )

    def test_ci_owned_app_inputs_route_to_registered_qemu_case(self) -> None:
        path = "apps/common/ivshmem/include/ivshmem.h"
        impact = ci_impact.analyze_changed_paths(
            ci_plan.WORKSPACE_ROOT, [Path(path)], {}
        )
        self.assertFalse(impact.full)
        self.assertEqual(impact.input_selections, ("axvisor:qemu:aarch64",))
        self.assertNotIn(path, impact.ignored_apps)

        rows = ci_plan.build_main_plan(
            ci_plan.replace(self.upstream, impact=impact)
        )["axvisor_matrix"]["include"]
        rows_by_id = {row["id"]: row for row in rows}
        self.assertIn("test-axvisor-aarch64-qemu-http-ivshmem", rows_by_id)
        self.assertIn(
            "qemu/aarch64/ivshmem-mix",
            selected_test_cases(
                rows_by_id["test-axvisor-aarch64-qemu-http-ivshmem"]["command"]
            ),
        )

    def test_starry_ivshmem_adapter_routes_to_starry_and_mix_qemu(self) -> None:
        path = "os/StarryOS/kernel/src/pseudofs/dev/ivshmem_session.rs"
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            package_dirs = {
                "starry-kernel": "os/StarryOS/kernel",
                "starryos": "os/StarryOS/starryos",
                "arceos-test-suit": "test-suit/arceos/rust",
                "axvisor": "os/axvisor",
            }
            packages = [
                {
                    "id": f"path+file:///{name}#0.1.0",
                    "name": name,
                    "manifest_path": str(root / relative / "Cargo.toml"),
                }
                for name, relative in package_dirs.items()
            ]
            ids = {package["name"]: package["id"] for package in packages}
            nodes = [
                {
                    "id": package["id"],
                    "deps": (
                        [{"pkg": ids["starry-kernel"], "dep_kinds": []}]
                        if package["name"] == "starryos"
                        else []
                    ),
                }
                for package in packages
            ]
            metadata = {
                "workspace_members": [package["id"] for package in packages],
                "packages": packages,
                "resolve": {"nodes": nodes},
            }
            impact = ci_impact.analyze_changed_paths(
                root,
                [Path(path)],
                {arch: metadata for arch in ci_impact.ARCH_TARGETS},
            )

        self.assertFalse(impact.full)
        self.assertEqual(impact.changed_packages, ("starry-kernel",))
        self.assertEqual(impact.affected_oses, ("starry",))
        self.assertEqual(impact.input_selections, ("axvisor:qemu:aarch64",))
        self.assertNotIn(path, impact.ignored_apps)

        plan = ci_plan.build_main_plan(ci_plan.replace(self.upstream, impact=impact))
        rows = self.assert_unique_ids(main_test_rows(plan))
        self.assertIn("test-starry-aarch64-qemu", rows)
        self.assertIn("test-axvisor-aarch64-qemu-http-ivshmem", rows)
        self.assertIn(
            "qemu/aarch64/ivshmem-mix",
            selected_test_cases(
                rows["test-axvisor-aarch64-qemu-http-ivshmem"]["command"]
            ),
        )

    def assert_unique_ids(
        self, rows: list[dict[str, Any]]
    ) -> dict[str, dict[str, Any]]:
        ids = [row["id"] for row in rows]
        self.assertEqual(
            len(ids),
            len(set(ids)),
            f"matrix check IDs must be unique: {ids}",
        )
        return {row["id"]: row for row in rows}

    def assert_selects_full_group(
        self, rows: dict[str, dict[str, Any]], group: str
    ) -> None:
        full_rows = self.assert_unique_ids(
            main_test_rows(ci_plan.build_main_plan(self.upstream))
        )
        selected_ids = {
            check_id for check_id, row in rows.items() if row["group"] == group
        }
        full_ids = {
            check_id for check_id, row in full_rows.items() if row["group"] == group
        }
        self.assertEqual(selected_ids, full_ids)


if __name__ == "__main__":
    unittest.main()
