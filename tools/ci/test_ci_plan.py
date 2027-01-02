#!/usr/bin/env python3

import contextlib
import importlib.util
import io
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


IVSHMEM_BENCHMARK_COMMAND = "cargo xtask benchmark --os axvisor --test ivshmem"
IVSHMEM_SHELL_BOUNDARIES = (
    ("prepare start", "prepare_check() {\\n", b"prepare_check() {\n"),
    ("middle newline", "device=\\n    for", b"device=\n    for"),
    ("prepare end", "}\\nprepare_check", b"}\nprepare_check"),
    ("wrapper if", "\\nif [ ! -x", b"\nif [ ! -x"),
)


def ivshmem_shell_byte_violations(source: str) -> list[str]:
    """Check only detach bytes and selected newline boundaries in shell_cmd."""
    document = tomllib.loads(source)
    commands = [
        step["shell_cmd"].encode("utf-8")
        for step in document["shell_check_steps"]
        if "shell_cmd" in step
    ]
    violations = []
    if [command for command in commands if b"\x18" in command] != [b"\x18h"] * 3:
        violations.append("detach bytes")
    for label, _, decoded_boundary in IVSHMEM_SHELL_BOUNDARIES:
        if not any(decoded_boundary in command for command in commands):
            violations.append(label)
    return violations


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
command = "cargo xtask app qemu --os starry --all --arch x86_64"

[[check]]
id = "smoke-a"
name = "A smoke"
cache_key = "fixture-a"
command = "cargo xtask app qemu --os starry --all --arch aarch64"

[[check]]
id = "nix-host"
name = "Nix host"
runner = "ubuntu-host"
command = "cargo xtask app qemu --os starry --arch x86_64 --app special --cap fixture"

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
            helper = root / "apps/starry/alpha/c"
            helper.mkdir()
            (helper / "prebuild.sh").touch()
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
                    self.assertEqual(row["command"], f"cargo xtask app qemu --os starry --app alpha --arch {arch}")
                    self.assertEqual(
                        {k: v for k, v in row.items() if k not in {"id", "name", "command"}},
                        {k: v for k, v in template.items() if k not in {"id", "name", "command"}},
                    )
                self.assertEqual(rows(arches=("aarch64",)), [original[1]])
                self.assertEqual(rows(arches=("x86_64",)), [original[0], original[2]])
                self.assertEqual(rows(apps=("special",)), [original[2]])
                self.assertEqual(len(rows(apps=("tools/beta",))), 1)
                self.assertEqual(len(rows(apps=("alpha",), arches=("aarch64",))), 1)
                lint = ci_plan.replace(manual, enabled_boolean_inputs=frozenset({"run_clippy_all"}))
                self.assertEqual(rows(lint, apps=("alpha",))[-1]["command"], "cargo xtask clippy --all")
                for apps, arches in (
                    (("missing",), ()), (("../alpha",), ()), (("alpha;true",), ()),
                    (("tools",), ()), (("alpha/c",), ()), (("tools/beta",), ("aarch64",)),
                    (("alpha",), ("unknown",)), (("special",), ("aarch64",)),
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
        self.assertCountEqual(
            [row["command"] for row in rows if "stress/system-concurrency" in row["command"]],
            [
                f"cargo xtask app qemu --os starry --app stress/system-concurrency --arch {arch}"
                for arch in ("aarch64", "loongarch64", "riscv64", "x86_64")
            ],
        )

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
                system = [row for row in rows if row["command"].startswith("cargo xtask test ")]
                apps = [row for row in rows if row["command"].startswith("cargo xtask app qemu --os axvisor ")]
                self.assertTrue(system)
                self.assertTrue(apps)
                self.assertEqual(len(rows), len(system) + len(apps))
                self.assertTrue(all("--tier nightly" in row["command"] for row in system))
                self.assertFalse(any("--tier" in row["command"] for row in apps))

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
        ivshmem_check = next(
            check
            for check in checks
            if check["id"] == "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem"
        )
        self.assertEqual(
            ivshmem_check["suite"],
            [{
                "kind": "axvisor-board",
                "board": "orangepi-5-plus",
                "cases": [
                    "board-orangepi-5-plus/ivshmem-benchmark",
                    "board-orangepi-5-plus/ivshmem-latency",
                ],
            }],
        )
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="schedule",
        )

        plan = ci_plan.build_benchmarks_plan(context)
        manual = ci_plan.build_benchmarks_plan(
            ci_plan.replace(context, event_name="workflow_dispatch")
        )
        self.assertEqual(manual, plan)
        for event_name, benchmark_plan in (
            ("schedule", plan),
            ("workflow_dispatch", manual),
        ):
            with self.subTest(event=event_name):
                ivshmem_rows = [
                    row
                    for row in benchmark_plan["axvisor_performance_matrix"]["include"]
                    if row["id"]
                    == "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem"
                ]
                self.assertEqual(len(ivshmem_rows), 1)
                self.assertEqual(ivshmem_rows[0]["command"], IVSHMEM_BENCHMARK_COMMAND)

        self.assertEqual(
            set(plan),
            {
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

        component_rows = {
            row["id"]: row
            for row in arceos_rows
            if row["id"].startswith("arceos-performance-component-")
        }
        self.assertEqual(
            {
                row["id"]: (row["command"], row["resource_group"])
                for row in component_rows.values()
            },
            {
                f"arceos-performance-component-{mode}-orangepi-5-plus": (
                    f"cargo xtask benchmark --os arceos --test component-{mode}",
                    "orangepi-5-plus",
                )
                for mode in ("load", "call")
            },
        )
        runtime_rows = [
            row
            for row in arceos_rows
            if row["id"] == "arceos-performance-runtime-memory-aarch64"
        ]
        self.assertEqual(len(runtime_rows), 1)
        runtime_row = runtime_rows[0]
        rows = arceos_rows + axvisor_rows + starry_qemu_rows + starry_board_rows
        self.assertEqual(len(rows), len(expected_ids))
        self.assertEqual({row["id"] for row in rows}, expected_ids)
        for row in rows:
            commands = row["command"].splitlines()
            systems = (
                ["linux", "starry"]
                if row["group"] == ci_plan.STARRY_APPS_BENCHMARK_GROUP
                else [row["group"].lower()]
            )
            test = commands[0].split()[-1]
            self.assertEqual(
                commands,
                [f"cargo xtask benchmark --os {os_name} --test {test}" for os_name in systems],
                row["id"],
            )
        self.assertTrue(all(row["performance_report"] for row in rows))
        for row in arceos_rows:
            self.assertEqual(row["group"], "ArceOS")
            self.assertEqual(row["performance_artifact_prefix"], "arceos-nightly-performance")
            self.assertEqual(row["cache_key"], "")
        for row in component_rows.values():
            self.assertIn("board", row["runs_on"])
            self.assertTrue(row["resource_group"])
        self.assertNotIn("board", runtime_row["runs_on"])
        self.assertIn("qcs", runtime_row["runs_on"])
        self.assertEqual(runtime_row["resource_group"], "")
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
        self.assertTrue(all("Linux" in row["name"] for row in starry_rows))
        for row in rows:
            self.assertFalse(row["download_xtask_bin_artifact"], row["id"])
            self.assertFalse(row["upload_xtask_bin_artifact"], row["id"])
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
        with self.assertRaises(ci_plan.PlanError):
            ci_plan.build_benchmarks_plan(
                ci_plan.replace(context, event_name="pull_request")
            )

    def test_benchmark_commands_require_canonical_invocations_for_each_group(self) -> None:
        for command in (
            "bash tests/benchmarks/arceos/runtime-memory/benchmark.sh",
            "cargo xtask benchmark --os axvisor --test runtime-memory",
            "echo start\ncargo xtask benchmark --os arceos --test runtime-memory",
        ):
            with self.subTest(command=command), self.assertRaisesRegex(
                ci_plan.PlanError,
                "single canonical `cargo xtask benchmark",
            ):
                ci_plan._validate_benchmark_command(
                    {"group": "ArceOS", "command": command},
                    "benchmarks.toml:1",
                )

        linux = "cargo xtask benchmark --os linux --test uvc"
        starry = "cargo xtask benchmark --os starry --test uvc"
        for command in (
            starry,
            linux,
            f"{starry}\n{linux}",
            f"{linux}\n{starry}-rknn",
            f"{linux}\n{starry} || true",
        ):
            with self.subTest(command=command), self.assertRaises(ci_plan.PlanError):
                ci_plan._validate_benchmark_command(
                    {"group": ci_plan.STARRY_APPS_BENCHMARK_GROUP, "command": command},
                    "benchmarks.toml:1",
                )

    def test_selected_ivshmem_configs_decode_shell_bytes(self):
        checks = ci_plan.load_catalog((ci_plan.BENCHMARK_MANIFEST,))
        check = next(
            check
            for check in checks
            if check["id"] == "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem"
        )
        suite, = check["suite"]
        root = ci_plan.WORKSPACE_ROOT / "tests/benchmarks/axvisor"
        for case in suite["cases"]:
            with self.subTest(case=case):
                config = root / case / f"board-{suite['board']}.toml"
                source = config.read_text(encoding="utf-8")
                self.assertEqual(ivshmem_shell_byte_violations(source), [])

                detach_source = source.replace("\\u0018h", "\\\\u0018h", 1)
                self.assertNotEqual(detach_source, source)
                self.assertEqual(
                    ivshmem_shell_byte_violations(detach_source),
                    ["detach bytes"],
                )

                for label, toml_boundary, _ in IVSHMEM_SHELL_BOUNDARIES:
                    broken_newline = source.replace(
                        toml_boundary,
                        toml_boundary.replace("\\", "\\\\"),
                        1,
                    )
                    self.assertNotEqual(broken_newline, source)
                    self.assertEqual(
                        ivshmem_shell_byte_violations(broken_newline),
                        [label],
                    )

    def test_axvisor_nightly_rejects_incremental_pr_mode(self):
        with self.assertRaises(ci_plan.PlanError):
            ci_plan.build_axvisor_nightly_plan(self.upstream)

    def test_component_benchmark_suite_paths_select_the_matching_modes(self) -> None:
        checks = ci_plan.load_catalog(ci_plan.MAIN_PLAN_MANIFESTS)
        for check in checks:
            if (
                check["phase"] != "benchmark"
                or check["group"] != ci_plan.ARCEOS_BENCHMARK_GROUP
                or not check["id"].startswith("arceos-performance-component-")
            ):
                continue
            suite, = check["suite"]
            self.assertEqual(suite["kind"], "arceos-app-board")
            self.assertTrue(suite["cases"])
            for case in suite["cases"]:
                with self.subTest(check_id=check["id"], case=case):
                    selections = ci_plan.resolve_suite_selections(
                        ci_plan.WORKSPACE_ROOT,
                        checks,
                        [f"tests/benchmarks/arceos/{case}"],
                    )
                    self.assertIn(
                        check["id"],
                        [selection.template_id for selection in selections],
                    )

        # The shared application directory selects both modes, while each mode's
        # own board and build configuration selects only that check.
        for filename, modes in (
            (None, ("load", "call")),
            ("run.sh", ("load", "call")),
            ("board-orangepi-5-plus.toml", ("load",)),
            ("build-aarch64-unknown-none-softfloat.toml", ("load",)),
            ("module/src/rr.rs", ("load",)),
            ("src/dynamic.rs", ("load",)),
            ("call-board.toml", ("call",)),
            ("call-build.toml", ("call",)),
            ("src/call.rs", ("call",)),
        ):
            path = "tests/benchmarks/arceos/component-bench" + (
                f"/{filename}" if filename else ""
            )
            with self.subTest(path=path):
                selections = ci_plan.resolve_suite_selections(
                    ci_plan.WORKSPACE_ROOT,
                    checks,
                    [path],
                )
                self.assertCountEqual(
                    [selection.template_id for selection in selections],
                    [
                        f"arceos-performance-component-{mode}-orangepi-5-plus"
                        for mode in modes
                    ],
                )

    def test_component_benchmark_path_reaches_main_plan_impact(self) -> None:
        path = "tests/benchmarks/arceos/component-bench/src/dynamic.rs"
        impact = analyze_changed_paths(
            ci_plan.WORKSPACE_ROOT,
            [Path(path)],
            {},
        )
        self.assertFalse(impact.full, impact.reason)
        self.assertTrue(impact.exclusive)
        self.assertEqual(impact.ignored_apps, ())
        self.assertEqual(impact.test_suite_paths, (path,))

        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits",
            repository_owner="rcore-os",
            event_name="pull_request",
            head_repository="rcore-os/tgoskits",
            impact=impact,
        )
        plan = ci_plan.build_main_plan(context)
        selected_ids = [
            row["id"]
            for row in plan["static_matrix"]["include"]
            + main_test_rows(plan)
        ]
        summary = ci_plan.render_summary(impact, selected_ids, [])
        self.assertIn("benchmark-host-checks", selected_ids)
        self.assertIn(f"- Test suites: `{path}`", summary)
        self.assertIn("- Ignored apps: none", summary)
        self.assertTrue(plan["static_required"])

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
        self.assertNotIn(
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem",
            test_rows,
        )
        self.assertFalse(
            any(
                row["command"] == IVSHMEM_BENCHMARK_COMMAND
                or "--tier nightly" in row["command"]
                for row in test_rows.values()
            )
        )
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
            suite = Path("tests/system/starry/qemu/example/qemu-aarch64.toml")
            (root / suite.parent).mkdir(parents=True)
            (root / suite).touch()
            (root / suite.parent / "build-aarch64-unknown-none-softfloat.toml").touch()
            suite_command = "cargo xtask test qemu --os starry --arch aarch64 --resource default"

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
            real_run = subprocess.run

            def run_with_fixture_metadata(command, **kwargs):
                if command[:2] == ["cargo", "metadata"]:
                    return metadata_result
                return real_run(command, **kwargs)

            output = root / "outputs"
            argv = [
                "ci_plan.py", "--mode", "main",
                "--repository", "rcore-os/tgoskits", "--repository-owner", "rcore-os",
                "--event-name", "pull_request", "--since-ref", "base",
                "--output-file", str(output), "--summary-file", str(root / "summary"),
            ]

            owner = root / "tests/system/starry/qemu/consumer"
            owner.mkdir(parents=True)
            (owner / "suite-policy.toml").write_text(
                '[target.aarch64]\ninputs = ["../../../../../apps/managed"]\n'
            )

            def run(paths: list[Path]) -> tuple[int, str]:
                output.unlink(missing_ok=True)
                stderr = io.StringIO()
                with (
                    patch.object(ci_plan, "WORKSPACE_ROOT", root),
                    patch.object(ci_plan, "MAIN_PLAN_MANIFESTS", (prepare, checks)),
                    patch.object(sys, "argv", argv),
                    patch("ci_impact.changed_paths_since", return_value=paths),
                    patch("ci_impact.load_metadata_by_arch", return_value=graphs),
                    patch.object(subprocess, "run", side_effect=run_with_fixture_metadata),
                    contextlib.redirect_stderr(stderr),
                ):
                    result = ci_plan.main()
                return result, stderr.getvalue()

            source = Path("apps/image/src/main.rs")
            config = Path("fixtures/runtime/build.toml")
            shared = Path("tests/fixtures/host-initramfs/marker")
            ordinary = Path("apps/image-ordinary/src/main.rs")
            for paths, selects_image, expected_suite in (
                ([source], True, None),
                ([Path("apps/image/build.toml")], True, None),
                ([config], True, None),
                ([Path("apps/managed/src/main.rs")], True, suite_command),
                ([suite.parent / "payload/src/main.rs"], True, suite_command),
                ([shared], True, suite_command),
                ([ordinary], False, None),
                ([suite], False, suite_command),
                ([suite, source, config, ordinary], True, suite_command),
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
        global_tool = analyze_changed_paths(
            ci_plan.WORKSPACE_ROOT, [Path("tools/axbuild/src/test/std.rs")], {}
        )
        self.assertTrue(global_tool.full)

        reference = None
        for event, git_ref, impact, uses_since in (
            ("pull_request", "refs/pull/1/merge", incremental, True),
            ("push", "refs/heads/topic", incremental, True),
            ("push", "refs/heads/topic", global_tool, False),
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
                    self.assertIn("qcs", row["runs_on"])
                    self.assertEqual(row["container_image"], "")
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

        catalog = {
            check["id"]: check
            for check in ci_plan.load_catalog(ci_plan.MAIN_MANIFESTS)
        }
        expected_workspace = {
            check_id
            for check_id, check in catalog.items()
            if check["phase"] == "test"
            and check["group"] == "Workspace"
            and not check.get("impact_targets")
            and not check.get("impact_packages")
            and not check.get("impact_paths")
        }
        self.assertEqual(set(rows), expected_workspace)
        self.assertTrue(plan["workspace_required"])
        for prefix in ("arceos", "starry", "axvisor"):
            self.assertFalse(plan[f"{prefix}_required"])
            self.assertEqual(plan[f"{prefix}_matrix"]["include"], [])

    def test_non_pr_events_ignore_impact_and_preserve_full_matrix(self) -> None:
        impact = ci_plan.CiImpact(
            full=False,
            reason="must be ignored outside pull requests",
            changed_paths=("components/arch/ax-cpu/src/arch/aarch64/mod.rs",),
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

    def test_system_tree_edits_select_whole_registered_groups_and_catalog_gate(self):
        # Include an unrecognised destination and a deleted source, a shared
        # input and a Markdown-only change. Python must not discover cases.
        for paths in (
            ["tests/system/starry/old/config.toml", "tests/system/starry/new/config.toml"],
            ["tests/system/starry/common/network/shared.h"],
            ["tests/system/starry/README.md"],
        ):
            with self.subTest(paths=paths):
                impact = analyze_changed_paths(ci_plan.WORKSPACE_ROOT, map(Path, paths), {})
                plan = ci_plan.build_main_plan(ci_plan.replace(self.upstream, impact=impact))
                rows = self.assert_unique_ids(main_test_rows(plan))
                self.assert_selects_full_group(rows, "Starry")
                self.assertFalse(plan["arceos_required"])
                self.assertTrue(plan["axvisor_required"])
                self.assertIn("test-orangepi-5-plus-robot-axvisor-guests", rows)
                self.assertNotIn("test-axvisor-riscv64-qemu-smoke-ipi", rows)
                self.assertFalse(any(check_id.startswith("suite-") for check_id in rows))
                self.assertEqual(
                    rows[ci_plan.SYSTEM_CATALOG_CHECK_ID]["command"], "cargo xtask ci check"
                )
                self.assertIn(
                    "cargo xtask test qemu --os starry --arch aarch64 --resource default",
                    rows["test-starry-aarch64-qemu"]["command"],
                )
                self.assertNotIn("--test-case", rows["test-starry-aarch64-qemu"]["command"])
                self.assertNotIn("--since", rows["test-starry-aarch64-qemu"]["command"])

    def test_system_since_requires_existing_paths_of_one_os(self):
        # Use a real Git diff so a rename cannot accidentally look like an
        # edit just because the destination is present in the checkout.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args: str) -> str:
                return subprocess.run(
                    ["git", "-c", "user.name=CI fixture", "-c", "user.email=ci@example.test",
                     "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *args],
                    cwd=root, text=True, capture_output=True, check=True,
                ).stdout.strip()

            git("init", "-q")
            starry = root / "tests/system/starry/common/check.toml"
            axvisor = root / "tests/system/axvisor/qemu/check.toml"
            readme = root / "README.md"
            qemu = root / "tests/system/axvisor/qemu/fixture/qemu-aarch64.toml"
            for path in (starry, axvisor, readme, qemu):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("base\n")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            git("branch", "candidate-base", base)

            # A proven QEMU-only edit cannot require a physical board,
            # including checks which only consume this OS as a guest.
            qemu.write_text("modified runtime\n")
            git("commit", "-qam", "only QEMU")
            impact = ci_impact.analyze_pull_request(root, "candidate-base")
            rows = main_test_rows(ci_plan.build_main_plan(ci_plan.replace(self.upstream, impact=impact)))
            commands = [row["command"] for row in rows]
            self.assertTrue(any("test qemu --os axvisor" in cmd for cmd in commands))
            self.assertFalse(any("test board" in cmd for cmd in commands))

            for scenario, expected_os in (
                ("modified", "starry"),
                ("renamed", None),
                ("deleted", None),
                ("added", None),
                ("other-os", None),
                ("ignored-path", None),
                ("missing-base", None),
            ):
                with self.subTest(scenario=scenario):
                    git("reset", "--hard", base)
                    starry.write_text("changed\n")
                    if scenario == "renamed":
                        git("mv", str(starry), str(starry.with_name("new.toml")))
                    elif scenario == "deleted":
                        starry.unlink()
                    elif scenario == "added":
                        starry.with_name("new.toml").write_text("new\n")
                    elif scenario == "other-os":
                        axvisor.write_text("changed\n")
                    elif scenario == "ignored-path":
                        readme.write_text("changed\n")
                    git("add", "-A")
                    git("commit", "-qm", scenario)
                    since_ref = "unavailable" if scenario == "missing-base" else "candidate-base"
                    impact = ci_impact.analyze_pull_request(root, since_ref)
                    self.assertEqual(impact.full, scenario == "missing-base")
                    context = ci_plan.replace(self.upstream, impact=impact)
                    with patch.dict(os.environ, {"CI_INCREMENTAL_FETCH_DEPTH": "37"}):
                        rows = self.assert_unique_ids(main_test_rows(ci_plan.build_main_plan(context)))
                    starry_row = rows["test-starry-aarch64-qemu"]
                    robot = rows["test-orangepi-5-plus-robot-axvisor-guests"]
                    starry_run, axvisor_run = [
                        line.partition(" || ")[0]
                        for line in robot["command"].splitlines()
                        if line.startswith("cargo ")
                    ]
                    self.assertNotIn("--since", axvisor_run)
                    if expected_os:
                        self.assertTrue(starry_row["command"].endswith(f" --since {base}"))
                        self.assertTrue(starry_run.endswith(f" --since {base}"))
                        self.assertEqual(starry_row["fetch_depth"], "37")
                        self.assertEqual(robot["fetch_depth"], "37")
                        # The same impact is not used on mainline pushes.
                        mainline = ci_plan.replace(context, event_name="push", git_ref="refs/heads/dev")
                        full_rows = self.assert_unique_ids(main_test_rows(ci_plan.build_main_plan(mainline)))
                        self.assertNotIn("--since", full_rows[starry_row["id"]]["command"])
                    else:
                        self.assertNotIn("--since", starry_row["command"])
                        self.assertNotIn("--since", starry_run)
                        self.assertEqual(starry_row["fetch_depth"], "1")

    def test_external_runtime_path_still_selects_its_main_check(self):
        for path, expected in (
            (
                "apps/common/ivshmem/peer.rs",
                ("test-axvisor-aarch64-qemu-smoke-axtest", "aarch64", "default"),
            ),
            (
                "components/virtualization/axvm/tests/vcpu-runtime/riscv64/qemu.toml",
                ("test-axvisor-riscv64-qemu-smoke-ipi", "riscv64", "default"),
            ),
        ):
            with self.subTest(path=path):
                if path.startswith("apps/"):
                    impact = analyze_changed_paths(ci_plan.WORKSPACE_ROOT, [Path(path)], {})
                    self.assertFalse(impact.full, impact.reason)
                else:
                    # Exercise the explicit path with no package signal.
                    impact = ci_plan.CiImpact(full=False, reason="fixture", changed_paths=(path,))
                plan = ci_plan.build_main_plan(ci_plan.replace(self.upstream, impact=impact))
                check_id, arch, resource = expected
                self.assertEqual(
                    [(row["id"], row["command"]) for row in plan["axvisor_matrix"]["include"]],
                    [(check_id, f"cargo xtask test qemu --os axvisor --arch {arch} --resource {resource}")],
                )

    def test_combined_system_check_runs_both_groups_after_failure(self):
        row = next(
            row for row in ci_plan.build_main_plan(self.upstream)["axvisor_matrix"]["include"]
            if row["id"] == "test-orangepi-5-plus-robot-axvisor-guests"
        )
        # A shell stub stands in only for Cargo. The generated Bash pipeline,
        # exit status, and independent group calls are all real.
        for failing_os in ("starry", "axvisor", ""):
            with self.subTest(failing_os=failing_os):
                stub = (
                    'cargo() { printf "CALL %s\\n" "$*"; '
                    'if [[ "$5" == "$FAIL_OS" ]]; then return 17; fi; }\n'
                )
                result = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", stub + row["command"]],
                    env={**os.environ, "FAIL_OS": failing_os},
                    text=True, capture_output=True, check=False,
                )
                calls = [line for line in result.stdout.splitlines() if line.startswith("CALL ")]
                self.assertEqual(calls, [
                    "CALL xtask test board --os starry --board orangepi-5-plus --resource robot-virtual",
                    "CALL xtask test board --os axvisor --board orangepi-5-plus --resource robot-virtual",
                ])
                self.assertEqual(result.returncode, int(bool(failing_os)))
                if failing_os:
                    self.assertIn(f"failed (exit 17): cargo xtask test board --os {failing_os}", result.stdout)

    def test_system_suite_shape_rejects_legacy_case_ownership_and_command_overrides(self):
        valid = {"kind": "starry-qemu", "arch": "aarch64"}
        check = {"id": "demo", "name": "Synthetic system group", "suite": [valid]}
        validated = ci_plan._validate_check(check, "fixture")
        self.assertEqual(ci_plan._check_command(validated, self.upstream),
                         "cargo xtask test qemu --os starry --arch aarch64 --resource default")
        for invalid in (
            {"suite": [{**valid, "cases": ["legacy"]}]},
            {"suite": [{**valid, "group": "boot"}]},
            {"suite": [{**valid, "board": "demo"}]},
            {"suite": [{**valid, "resource": ["invalid"]}]},
            {"suite": [{**valid, "tier": "nightly"}]},
            {"suite": [valid, {**valid, "resource": "default"}]},
            {"command": "true"},
            {"pull_request_command": "true"},
        ):
            with self.subTest(invalid=invalid), self.assertRaises(ci_plan.PlanError):
                ci_plan._validate_check({**check, **invalid}, "fixture")
        with self.assertRaisesRegex(ci_plan.PlanError, "tier"):
            ci_plan._validate_check(check, "fixture", phase="nightly")

    def test_benchmark_changes_run_host_checks_without_measurements_on_pr(self) -> None:
        for path, suite_only in (
            ("tests/benchmarks/arceos/runtime-memory/benchmark.sh", True),
            ("tests/benchmarks/arceos/scheduler-latency-bench/src/lib.rs", True),
            ("tests/benchmarks/starry/block-rw-bench/rust/tests/board_profiles.rs", True),
            ("tests/benchmarks/arceos/component-bench/module/src/rr.rs", True),
            ("tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/guest/src/convert.rs", True),
            (
                "tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/"
                "board-orangepi-5-plus.toml",
                True,
            ),
            (
                "tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-latency/"
                "board-orangepi-5-plus.toml",
                True,
            ),
            ("tools/axbuild/src/execution/board.rs", False),
        ):
            with self.subTest(path=path):
                impact = analyze_changed_paths(ci_plan.WORKSPACE_ROOT, [Path(path)], {})
                self.assertEqual(impact.exclusive, suite_only)
                plan = ci_plan.build_main_plan(ci_plan.replace(self.upstream, impact=impact))
                self.assertTrue(plan["static_required"])
                rows = self.assert_unique_ids(main_test_rows(plan))
                self.assertFalse(any(row["performance_report"] for row in rows.values()))
                self.assertNotIn(
                    "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem",
                    rows,
                )
                if suite_only:
                    self.assertEqual(set(rows), {"benchmark-host-checks", ci_plan.SYSTEM_CATALOG_CHECK_ID})
                host = rows["benchmark-host-checks"]
                self.assertEqual(host["group"], "Workspace")
                self.assertEqual(host["runs_on"], ["ubuntu-latest"])
                self.assertFalse(host["download_xtask_bin_artifact"])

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
        path = "tests/system/starry/qemu/generated-suite/config.toml"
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
                affected_packages=("shared", "starry"),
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
                changed_paths=("platforms/axplat-dyn/boards/future-board/starry/future-board-board.toml",),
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
        board_groups: dict[str, set[str]] = {}
        for row in (*main_rows, *nightly_rows, *benchmark_rows):
            check = catalog[row["id"]]
            registrations = [suite for suite in check.get("suite", ()) if "board" in suite]
            if not registrations:
                self.assertNotIn("board", row["runs_on"])
                self.assertEqual(row["resource_group"], "")
                continue
            self.assertIn("board", row["runs_on"])
            self.assertEqual(row["cache_key"], "")
            for suite in registrations:
                board = suite["board"]
                fixture = board
                if suite.get("resource") in {"dualguest", "robot-real"}:
                    fixture = f"{board}-robot-uart6"
                expected = fixture if fixture in declared_groups else ""
                self.assertEqual(row["resource_group"], expected)
                board_groups.setdefault(fixture, set()).add(row["resource_group"])

        for board, groups in board_groups.items():
            self.assertLessEqual(
                len(groups),
                1,
                f"one registered board must use one resource group: {board}",
            )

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
            source_path="tests/system/axvisor/synthetic/board-synthetic.toml",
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

    def test_main_check_cannot_have_application_only_impact(self) -> None:
        check = {
            "id": "fixture", "source": "fixture.toml", "phase": "test",
            "group": "Workspace",
        }
        packages = {"app": Path("apps/demo"), "tool": Path("tools/demo")}
        for scope in (
            {"impact_paths": ["tests/benchmarks/example"]},
            {"impact_packages": ["app"]},
            {"impact_paths": ["apps/example"], "impact_packages": ["app"]},
        ):
            with self.subTest(scope=scope):
                scoped = dict(check, **scope)
                with self.assertRaisesRegex(ci_plan.PlanError, "application/benchmark-only impact"):
                    ci_plan._validate_impact_contract([scoped], packages)
                # Real OS contracts may use applications as fixtures, and a
                # tool's own regression may consume an app wrapper.
                ci_plan._validate_impact_contract(
                    [dict(scoped, impact_targets=["starry:x86_64"])], packages
                )
                ci_plan._validate_impact_contract(
                    [dict(scoped, phase="starry_apps")], packages
                )
                ci_plan._validate_impact_contract(
                    [dict(scoped, impact_paths=[*scope.get("impact_paths", []), "tools/demo"])],
                    packages,
                )

    def test_manifest_defaults_and_impact_paths(self) -> None:
        with (
            tempfile.TemporaryDirectory() as temp_dir,
            patch.object(ci_plan, "WORKSPACE_ROOT", Path(temp_dir)),
            patch.object(ci_plan, "validate_suite_catalog"),
        ):
            root = Path(temp_dir)
            static_manifest = root / "static.toml"
            static_manifest.write_text(
                """\
schema_version = 3
phase = "static"
group = "Static"

[[check]]
id = "static-producer"
name = "Static producer"
upload_xtask_bin_artifact = true
command = "true"
""",
                encoding="utf-8",
            )
            test_manifest = root / "workspace.toml"
            test_manifest.write_text(
                """\
schema_version = 3
phase = "test"
group = "Workspace"

[defaults]
apk_region = "us"
download_xtask_bin_artifact = true
node_version = "24"

[[check]]
id = "inherits-defaults"
name = "Inherits defaults"
command = "true"

[[check]]
id = "path-gated"
name = "Path gated"
download_xtask_bin_artifact = false
apk_region = "local"
node_version = ""
impact_paths = ["tools/demo"]
command = "true"
""",
                encoding="utf-8",
            )
            checks = ci_plan.load_catalog((static_manifest, test_manifest))
            context = ci_plan.PlanContext(
                repository="rcore-os/tgoskits",
                repository_owner="rcore-os",
                event_name="pull_request",
                head_repository="rcore-os/tgoskits",
                impact=ci_plan.CiImpact(
                    full=False,
                    reason="unrelated",
                    changed_paths=("components/other/src/lib.rs",),
                ),
            )
            unrelated_plan = ci_plan._build_main_plan(checks, context)
            unrelated_rows = self.assert_unique_ids(main_test_rows(unrelated_plan))
            self.assertEqual(set(unrelated_rows), {"inherits-defaults"})
            self.assertEqual(unrelated_rows["inherits-defaults"]["apk_region"], "us")
            self.assertEqual(unrelated_rows["inherits-defaults"]["node_version"], "24")
            self.assertTrue(unrelated_rows["inherits-defaults"]["download_xtask_bin_artifact"])

            matching_context = ci_plan.replace(
                context,
                impact=ci_plan.CiImpact(
                    full=False,
                    reason="matching",
                    changed_paths=("tools/demo/src/lib.rs",),
                ),
            )
            matching_rows = self.assert_unique_ids(
                main_test_rows(ci_plan._build_main_plan(checks, matching_context))
            )
            self.assertEqual(set(matching_rows), {"inherits-defaults", "path-gated"})
            self.assertEqual(matching_rows["path-gated"]["apk_region"], "local")
            self.assertEqual(matching_rows["path-gated"]["node_version"], "")
            self.assertFalse(matching_rows["path-gated"]["download_xtask_bin_artifact"])

            bad_defaults = root / "bad-defaults.toml"
            bad_defaults.write_text(
                'schema_version = 3\nphase = "test"\ngroup = "Workspace"\n'
                '[defaults]\nid = "forbidden"\n'
                '[[check]]\nid = "a"\nname = "A"\ncommand = "true"\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ci_plan.PlanError, "defaults has unsupported fields"):
                ci_plan.load_catalog((bad_defaults,))

            bad_paths = root / "bad-paths.toml"
            bad_paths.write_text(
                'schema_version = 3\nphase = "test"\ngroup = "Workspace"\n'
                '[[check]]\nid = "a"\nname = "A"\nimpact_paths = ["../outside"]\ncommand = "true"\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ci_plan.PlanError, "relative repository paths"):
                ci_plan.load_catalog((bad_paths,))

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
