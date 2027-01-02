#!/usr/bin/env python3
"""Unit tests for the suite registrations of `ci_suite.py`.

Every fixture is synthetic: the temporary workspace declares its own package,
test target and config files, so the tests protect the routing and validation
rules instead of pinning the names of the migrated production cases.
"""

import importlib.util
from pathlib import Path
import sys
import tempfile
import textwrap
import unittest

MODULE_PATH = Path(__file__).with_name("ci_suite.py")
sys.path.insert(0, str(MODULE_PATH.parent))
SPEC = importlib.util.spec_from_file_location("ci_suite", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_suite = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_suite)

DEMO_CASE_DIR = "tests/benchmarks/axvisor/board-demo/demo"
DEMO_BUILD = f"{DEMO_CASE_DIR}/build-aarch64-unknown-none-softfloat.toml"
DEMO_BOARD = f"{DEMO_CASE_DIR}/board-demo.toml"
DEMO_CHECK_ID = "check-demo"
QEMU_CASE_DIR = "components/virtualization/demo/tests/case"
QEMU_BUILD = f"{QEMU_CASE_DIR}/build-aarch64-unknown-none-softfloat.toml"
QEMU_RUN = f"{QEMU_CASE_DIR}/qemu-aarch64.toml"


def write_package(root: Path, name: str, test: str, harness: bool) -> None:
    directory = root / "vendored" / name
    directory.mkdir(parents=True)
    (directory / "Cargo.toml").write_text(
        textwrap.dedent(
            f"""\
            [package]
            name = "{name}"

            [[test]]
            name = "{test}"
            path = "tests/{test}.rs"
            harness = {str(harness).lower()}
            """
        ),
        encoding="utf-8",
    )


def write_board_case(root: Path, package: str, test: str, harness: bool = False) -> None:
    """Create the legacy `board-*.toml` layout plus the ktest config files."""
    (root / DEMO_CASE_DIR).mkdir(parents=True)
    write_package(root, package, test, harness)
    (root / DEMO_BUILD).write_text(
        'target = "aarch64-unknown-none-softfloat"\n', encoding="utf-8"
    )
    (root / DEMO_BOARD).write_text('board_type = "Demo-Board"\n', encoding="utf-8")
    (root / DEMO_CASE_DIR / "guest-builds.toml").write_text(
        "arceos_build_configs = []\n", encoding="utf-8"
    )


def write_qemu_case(root: Path, package: str, test: str) -> None:
    """Create the package-owned build and QEMU configs of a ktest qemu unit."""
    (root / QEMU_CASE_DIR).mkdir(parents=True)
    write_package(root, package, test, harness=False)
    (root / QEMU_BUILD).write_text(
        'target = "aarch64-unknown-none-softfloat"\n', encoding="utf-8"
    )
    (root / QEMU_RUN).write_text("args = []\n", encoding="utf-8")


def check_with(registration: dict, *, name: str = "Board Demo · Suites") -> dict:
    return {
        "id": DEMO_CHECK_ID,
        "name": name,
        "command": (
            f"cargo xtask ktest board -p {registration.get('package')} "
            f"--test {registration.get('test')}"
        ),
        "suite": [registration],
    }


def board_registration(**overrides: object) -> dict:
    registration = {
        "kind": "ktest-board",
        "package": "demo-package",
        "test": "demo_case",
        "board": "demo",
        "config": DEMO_BUILD,
        "board_config": DEMO_BOARD,
    }
    registration.update(overrides)
    return registration


def qemu_registration(**overrides: object) -> dict:
    registration = {
        "kind": "ktest-qemu",
        "package": "demo-package",
        "test": "demo_case",
        "arch": "aarch64",
        "config": QEMU_BUILD,
        "qemu_config": QEMU_RUN,
    }
    registration.update(overrides)
    return registration


class KtestBoardSuiteTests(unittest.TestCase):
    def test_declared_config_routes_to_the_owning_check(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case")
            check = check_with(board_registration())

            ci_suite.validate_suite_catalog(root, [check])
            selections = ci_suite.resolve_suite_selections(root, [check], [DEMO_BOARD])

        self.assertEqual(len(selections), 1)
        self.assertEqual(selections[0].template_id, DEMO_CHECK_ID)
        self.assertEqual(selections[0].command, check["command"])

    def test_shared_sources_route_to_the_nested_ktest_profile(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case")
            source_root = Path(DEMO_CASE_DIR).parent
            check = check_with(board_registration(cases=[source_root.as_posix()]))
            ci_suite.validate_suite_catalog(root, [check])
            selections = ci_suite.resolve_suite_selections(
                root, [check], [DEMO_BOARD, f"{source_root}/guest/src/main.rs"]
            )
            self.assertEqual([s.template_id for s in selections], [DEMO_CHECK_ID])

            check["suite"][0]["cases"] = ["vendored"]
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "declared config"):
                ci_suite.validate_suite_catalog(root, [check])

    def test_case_directory_owner_route_is_stable_across_files(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case")
            check = check_with(board_registration())
            neighbour = f"{DEMO_CASE_DIR}/guest-builds.toml"

            declared = ci_suite.resolve_suite_selections(root, [check], [DEMO_BUILD])
            adjacent = ci_suite.resolve_suite_selections(root, [check], [neighbour])

        # Two files of one execution unit produce one row, not one row each.
        self.assertEqual(len(adjacent), 1)
        self.assertEqual(adjacent[0].row_id, declared[0].row_id)
        self.assertEqual(adjacent[0].source_path, neighbour)

    def test_unknown_package_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case")
            check = check_with(board_registration(package="missing-package"))

            with self.assertRaises(ci_suite.SuiteRouteError) as caught:
                ci_suite.validate_suite_catalog(root, [check])

        self.assertIn("missing-package", str(caught.exception))

    def test_target_must_be_a_harness_false_test(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case", harness=True)

            with self.assertRaises(ci_suite.SuiteRouteError) as caught:
                ci_suite.validate_suite_catalog(root, [check_with(board_registration())])

        self.assertIn("demo_case", str(caught.exception))

    def test_missing_config_file_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case")
            check = check_with(
                board_registration(board_config=f"{DEMO_CASE_DIR}/board-absent.toml")
            )

            with self.assertRaises(ci_suite.SuiteRouteError) as caught:
                ci_suite.validate_suite_catalog(root, [check])

        self.assertIn("board-absent.toml", str(caught.exception))

    def test_unowned_suite_path_fails_instead_of_being_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_board_case(root, "demo-package", "demo_case")

            # A discoverable case without any registration must fail the plan
            # instead of silently dropping the change.
            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.resolve_suite_selections(root, [], [DEMO_BOARD])


ARCEOS_APP_ROOT = "tests/benchmarks/arceos"


def write_arceos_app(root: Path, name: str = "demo-bench") -> None:
    """Create the runner, board and build files of an ArceOS board benchmark."""
    directory = root / ARCEOS_APP_ROOT / name
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "run.sh").write_text("#!/bin/sh\n", encoding="utf-8")
    (directory / "board-demo.toml").write_text(
        'board_type = "Demo-Board"\n', encoding="utf-8"
    )
    (directory / "call-board.toml").write_text(
        'board_type = "Demo-Board"\n', encoding="utf-8"
    )
    (directory / "build-aarch64-unknown-none-softfloat.toml").write_text(
        'target = "aarch64-unknown-none-softfloat"\n', encoding="utf-8"
    )


def arceos_app_check(check_id: str, command: str, cases: list[str]) -> dict:
    return {
        "id": check_id,
        "name": f"{check_id} benchmark",
        "command": command,
        "suite": [
            {"kind": "arceos-app-board", "board": "orangepi-5-plus", "cases": cases}
        ],
    }


class ArceosAppSuiteTests(unittest.TestCase):
    def test_declared_application_paths_route_to_the_owning_check(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_arceos_app(root)
            check = arceos_app_check(
                "check-arceos-bench",
                "tests/benchmarks/arceos/demo-bench/run.sh board --raw",
                ["demo-bench", "demo-bench/board-demo.toml"],
            )

            ci_suite.validate_suite_catalog(root, [check])
            board = ci_suite.resolve_suite_selections(
                root, [check], ["tests/benchmarks/arceos/demo-bench/board-demo.toml"]
            )
            runner = ci_suite.resolve_suite_selections(
                root, [check], ["tests/benchmarks/arceos/demo-bench/run.sh"]
            )

        self.assertEqual(
            [selection.template_id for selection in board], ["check-arceos-bench"]
        )
        self.assertEqual(
            [selection.template_id for selection in runner], ["check-arceos-bench"]
        )
        self.assertEqual(board[0].command, "tests/benchmarks/arceos/demo-bench/run.sh board --raw")
        # Two files of one benchmark produce one row, not one row per declared path.
        self.assertEqual(board[0].row_id, runner[0].row_id)
        self.assertEqual(board[0].source_path, "tests/benchmarks/arceos/demo-bench/board-demo.toml")

    def test_shared_case_selects_every_owner_and_the_deepest_case_wins(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_arceos_app(root)
            checks = [
                arceos_app_check(
                    "check-load",
                    "tests/benchmarks/arceos/demo-bench/run.sh board load --raw",
                    ["demo-bench", "demo-bench/board-demo.toml"],
                ),
                arceos_app_check(
                    "check-call",
                    "tests/benchmarks/arceos/demo-bench/run.sh board call --raw",
                    ["demo-bench", "demo-bench/call-board.toml"],
                ),
            ]

            ci_suite.validate_suite_catalog(root, checks)
            for path, expected in (
                ("tests/benchmarks/arceos/demo-bench", ["check-load", "check-call"]),
                ("tests/benchmarks/arceos/demo-bench/run.sh", ["check-load", "check-call"]),
                ("tests/benchmarks/arceos/demo-bench/board-demo.toml", ["check-load"]),
                ("tests/benchmarks/arceos/demo-bench/call-board.toml", ["check-call"]),
            ):
                with self.subTest(path=path):
                    selections = ci_suite.resolve_suite_selections(
                        root, checks, [path]
                    )
                    self.assertCountEqual(
                        [selection.template_id for selection in selections],
                        expected,
                    )

    def test_registration_must_declare_cases(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_arceos_app(root)
            check = arceos_app_check("check-arceos-bench", "fixture", ["demo-bench"])
            check["suite"][0].pop("cases")

            with self.assertRaises(ci_suite.SuiteRouteError) as caught:
                ci_suite.validate_suite_catalog(root, [check])

        self.assertIn("must declare cases", str(caught.exception))

    def test_missing_case_path_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_arceos_app(root)
            check = arceos_app_check(
                "check-arceos-bench", "fixture", ["demo-bench", "demo-bench/absent.toml"]
            )

            with self.assertRaises(ci_suite.SuiteRouteError) as caught:
                ci_suite.validate_suite_catalog(root, [check])

        self.assertIn("demo-bench/absent.toml", str(caught.exception))

    def test_unowned_application_path_fails_instead_of_being_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_arceos_app(root)

            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.resolve_suite_selections(
                    root, [], ["tests/benchmarks/arceos/demo-bench/run.sh"]
                )


class KtestQemuSuiteTests(unittest.TestCase):
    def test_arch_must_match_the_build_target(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_qemu_case(root, "demo-package", "demo_case")
            check = check_with(qemu_registration(arch="x86_64"), name="QEMU demo")

            with self.assertRaises(ci_suite.SuiteRouteError) as caught:
                ci_suite.validate_suite_catalog(root, [check])

        self.assertIn("x86_64", str(caught.exception))

    def test_matching_arch_validates_and_routes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write_qemu_case(root, "demo-package", "demo_case")
            check = check_with(qemu_registration(), name="QEMU demo")

            ci_suite.validate_suite_catalog(root, [check])
            selections = ci_suite.resolve_suite_selections(root, [check], [QEMU_RUN])

        self.assertEqual(len(selections), 1)
        self.assertEqual(selections[0].template_id, DEMO_CHECK_ID)



class BenchmarkSuiteTests(unittest.TestCase):
    def test_script_case_routes_only_its_own_files_and_requires_a_matching_build(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            case = Path("tests/benchmarks/arceos/demo")
            (root / case).mkdir(parents=True)
            script = case / "benchmark.sh"
            build = root / case / "arceos-build.toml"
            build.write_text('target = "aarch64-unknown-none-softfloat"\n')
            check = {
                "id": "demo",
                "command": "cargo xtask benchmark --os arceos --test demo",
                "suite": [{
                    "kind": "arceos-benchmark-qemu",
                    "arch": "aarch64",
                    "cases": ["demo"],
                }],
            }
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "benchmark.sh"):
                ci_suite.validate_suite_catalog(root, [check])

            (root / script).touch()
            ci_suite.validate_suite_catalog(root, [check])
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "canonical benchmark command"):
                ci_suite.validate_suite_catalog(
                    root,
                    [{**check, "command": f"bash {script}"}],
                )
            selection, = ci_suite.resolve_suite_selections(
                root, [check], [script.as_posix(), (case / "guest/src/main.rs").as_posix()]
            )
            self.assertEqual(selection.command, check["command"])
            self.assertFalse(ci_suite.check_matches_input(check, "arceos:qemu:aarch64"))
            self.assertFalse(ci_suite.check_matches_input(check, "arceos:all"))
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "not registered"):
                ci_suite.resolve_suite_selections(root, [check], ["tests/benchmarks/starry/demo/run.py"])

            build.write_text('target = "x86_64-unknown-none"\n')
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "x86_64-unknown-none"):
                ci_suite.validate_suite_catalog(root, [check])

    def test_benchmark_runtime_case_preserves_registered_command(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            write_board_case(root, "demo-package", "demo_case")
            command = "cargo xtask benchmark --os axvisor --test demo"
            check = {
                "id": "benchmark-axvisor-demo",
                "name": "Board Demo · benchmark",
                "command": command,
                "benchmark": True,
                "phase": "benchmark",
                "suite": [{
                    "kind": "axvisor-board",
                    "board": "demo",
                    "cases": ["board-demo/demo"],
                }],
            }
            ci_suite.validate_suite_catalog(root, [check])
            selection, = ci_suite.resolve_suite_selections(root, [check], [DEMO_BOARD])

        self.assertEqual(selection.template_id, check["id"])
        self.assertEqual(selection.command, command)

    def test_axvisor_nightly_app_is_not_a_system_group(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            app = Path("apps/axvisor/normal/demo/timers")
            (root / app).mkdir(parents=True)
            command = "cargo xtask app qemu --os axvisor --arch aarch64 --app demo/timers"
            check = {
                "id": "nightly-demo",
                "name": "QEMU demo · timer stress",
                "phase": "nightly",
                "command": command,
                "impact_paths": ["apps/axvisor/normal/guest.toml"],
                "suite": [{
                    "kind": "axvisor-app-qemu",
                    "arch": "aarch64",
                    "cases": ["demo/timers"],
                }],
            }
            ci_suite.validate_suite_catalog(root, [check])
            selection, = ci_suite.resolve_suite_selections(
                root, [check], [f"{app}/case.toml", f"{app}/guest.sh", "apps/axvisor/normal/guest.toml"]
            )
            self.assertEqual(selection.command, command)
            self.assertFalse(ci_suite.check_matches_input(check, "axvisor:qemu:aarch64"))
            self.assertEqual(ci_suite.resolve_suite_selections(
                root, [check], ["tests/system/axvisor/qemu/aarch64/timers/case.toml"]
            ), [])


if __name__ == "__main__":
    unittest.main()
