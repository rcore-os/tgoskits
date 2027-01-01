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

    def test_ordinary_axvisor_board_case_keeps_generated_batch_command(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            write_board_case(root, "demo-package", "demo_case")
            check = {
                "id": "axvisor-board-demo",
                "name": "Board Demo · suites",
                "command": "fixture",
                "suite": [{
                    "kind": "axvisor-board",
                    "board": "demo",
                    "cases": ["board-demo/demo"],
                }],
            }
            ci_suite.validate_suite_catalog(root, [check])
            selection, = ci_suite.resolve_suite_selections(root, [check], [DEMO_BOARD])

        self.assertEqual(
            selection.command,
            "cargo xtask axvisor test board --test-case board-demo/demo --board demo",
        )


class CpuManifestRoutingTests(unittest.TestCase):
    ARCEOS = Path("tests/system/arceos")
    CPU_COMMON = ARCEOS / "common/cpu"
    CPU_QEMU = ARCEOS / "qemu/cpu"
    BOARD = ARCEOS / "board/demo"

    def make_workspace(self, root: Path) -> list[dict]:
        cpu = root / self.CPU_COMMON
        cpu.mkdir(parents=True)
        (cpu / "Cargo.toml").write_text(
            '[package]\nname = "cpu-fixture"\n[features]\nio = ["io-backend"]\nio-backend = []\n'
        )
        qemu = root / self.CPU_QEMU
        declarations = ['schema_version = 1', 'run_order = ["alpha", "beta"]']
        checks = []
        for name, arch, image in [("alpha", "aarch64", "std"), ("beta", "x86_64", "freestanding")]:
            directory = qemu / "normal/configs" / arch / name
            directory.mkdir(parents=True)
            (directory / "build.toml").write_text('features = []\n')
            (directory / "qemu.toml").write_text('args = []\n')
            declarations.append(f"""
[batches.{name}]
arch = "{arch}"
image = "{image}"
mode = "normal"
build_config = "configs/{arch}/{name}/build.toml"
qemu_config = "configs/{arch}/{name}/qemu.toml"
[[batches.{name}.tests]]
id = "delivery"
name = "real I/O capability"
entry = "cpu_tests::io::run"
features = ["cpu-tests/io"]
""")
            checks.append({"id": f"cpu-{arch}", "name": f"CPU {arch}", "command": "fixture", "suite": [
                {"kind": "arceos-qemu", "arch": arch, "group": "cpu"}]})
        (qemu / "normal/suite.toml").write_text("\n".join(declarations))
        board = root / self.BOARD / "probe"
        board.mkdir(parents=True)
        (board / "build-aarch64-unknown-none-softfloat.toml").write_text(
            'package = "arceos-cpu-normal-freestanding"\nfreestanding = true\n'
            'target = "aarch64-unknown-none-softfloat"\n')
        (board / "board-demo.toml").write_text('board_type = "Demo"\n')
        (board.parent / "suite.toml").write_text('''
schema_version = 1
board = "demo"
run_order = ["probe"]
[batches.probe]
arch = "aarch64"
image = "freestanding"
executor = "cpu"
package = "arceos-cpu-normal-freestanding"
build_config = "probe/build-aarch64-unknown-none-softfloat.toml"
board_config = "probe/board-demo.toml"
[[batches.probe.tests]]
id = "io"
name = "board I/O capability"
entry = "cpu_tests::io::run"
returns = "unit"
features = ["cpu-tests/io"]
''')
        checks.append({"id": "board-io", "name": "Board I/O", "command": "fixture", "suite": [
            {"kind": "arceos-board", "board": "demo", "cases": ["probe"]}]})
        return checks

    def test_shared_capability_selects_declared_qemu_and_board_consumers(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checks = self.make_workspace(root)
            ci_suite.validate_suite_catalog(root, checks)
            all_consumers = {"cpu-aarch64", "cpu-x86_64", "board-io"}
            selections = ci_suite.resolve_suite_selections(root, checks, [(self.CPU_COMMON / "src/io_backend.rs").as_posix()])
            self.assertEqual({item.template_id for item in selections}, all_consumers)
            self.assertTrue(any("--test-case alpha" in item.command for item in selections))
            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.resolve_suite_selections(root, checks, ["tests/system/arceos/retired-platform/io.rs"])
            for path, consumers in [
                (self.CPU_QEMU / "normal/configs/x86_64/beta/qemu.toml", {"cpu-x86_64"}),
                (self.CPU_COMMON / "normal/main.rs", all_consumers),
                (self.CPU_COMMON / "normal/build.rs", all_consumers),
                (self.CPU_COMMON / "normal/freestanding/Cargo.toml", {"cpu-x86_64", "board-io"}),
                (self.CPU_QEMU / "normal/suite.toml", {"cpu-aarch64", "cpu-x86_64"}),
            ]:
                with self.subTest(path=path):
                    rows = ci_suite.resolve_suite_selections(root, checks, [path.as_posix()])
                    self.assertEqual({item.template_id for item in rows}, consumers)

            old = self.ARCEOS / "cpu/normal/std/Cargo.toml"
            current = self.CPU_QEMU / "Cargo.toml"
            std_entry, = ci_suite.resolve_suite_selections(
                root, checks, [old.as_posix(), current.as_posix()]
            )
            self.assertEqual(std_entry.template_id, "cpu-aarch64")
            self.assertEqual(std_entry.source_path, current.as_posix())

    def test_board_scoped_source_routes_only_its_board_consumers(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checks = self.make_workspace(root)
            manifest = root / self.BOARD / "suite.toml"
            manifest.write_text(manifest.read_text().replace(
                "cpu_tests::io::run", "cpu_tests::board::demo::io::run"
            ))
            for source in ["src/board/demo/io.rs", "src/board/demo/mod.rs", "src/board/mod.rs"]:
                selections = ci_suite.resolve_suite_selections(
                    root, checks, [(self.CPU_COMMON / source).as_posix()]
                )
                self.assertEqual({item.template_id for item in selections}, {"board-io"})
            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.resolve_suite_selections(root, checks, [
                    (self.CPU_COMMON / "src/board/other/io.rs").as_posix()
                ])

    def test_board_manifest_routes_shared_changes_without_directory_duplicates(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checks = self.make_workspace(root)
            source = (self.BOARD / "suite.toml").as_posix()
            selections = ci_suite.resolve_suite_selections(root, checks, [source])
            self.assertEqual(len(selections), 1)
            self.assertIn("--test-case probe", selections[0].command)
            manifest = root / source
            original = manifest.read_text()
            for invalid in [original.replace('run_order = ["probe"]', 'run_order = []'),
                    original.replace('returns = "unit"', 'returns = "result"'),
                    original.replace('features = ["cpu-tests/io"]', 'features = "cpu-tests/io"')]:
                manifest.write_text(invalid)
                with self.assertRaises(ci_suite.SuiteRouteError):
                    ci_suite.validate_suite_catalog(root, checks)

    def test_rust_member_source_routes_qemu_and_its_declared_board_batch(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checks = self.make_workspace(root)
            manifest = root / self.BOARD / "suite.toml"
            manifest.write_text(manifest.read_text().replace('executor = "cpu"', 'executor = "rust"')
                .replace('entry = "cpu_tests::io::run"', 'entry = "crate::task::delivery::run"')
                .replace('features = ["cpu-tests/io"]', 'features = ["task-delivery"]')
                .replace('image = "freestanding"', 'image = "std"')
                .replace('package = "arceos-cpu-normal-freestanding"', 'package = "arceos-test-suit"')
                .replace('returns = "unit"', 'returns = "result"'))
            (manifest.parent / "probe/build-aarch64-unknown-none-softfloat.toml").write_text(
                'package = "arceos-test-suit"\ntarget = "aarch64-unknown-none-softfloat"\n'
            )
            checks.append({"id": "rust-qemu", "name": "Rust fixture", "suite": [
                {"kind": "arceos-qemu", "arch": "aarch64"}]})
            for source, registered in [
                ("common/rust/src/task/delivery.rs", {"board-io", "rust-qemu"}),
                ("common/rust/src/task/unrelated.rs", {"rust-qemu"}),
                ("qemu/rust/cases/task-delivery/qemu-aarch64.toml", {"rust-qemu"}),
            ]:
                with self.subTest(source=source):
                    selections = ci_suite.resolve_suite_selections(
                        root, checks, [(self.ARCEOS / source).as_posix()]
                    )
                    self.assertEqual({item.template_id for item in selections}, registered)
                    qemu = next(item for item in selections if item.template_id == "rust-qemu")
                    command = "cargo xtask arceos test qemu --arch aarch64 --test-group rust"
                    if source.startswith("qemu/"):
                        command += " --test-case task-delivery"
                    self.assertEqual(qemu.command, command)

    def test_missing_cpu_runtime_is_rejected_and_arch_specific_sources_stay_scoped(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checks = self.make_workspace(root)
            selections = ci_suite.resolve_suite_selections(
                root, checks, [(self.CPU_COMMON / "src/io/aarch64.rs").as_posix()]
            )
            self.assertEqual({item.template_id for item in selections}, {"cpu-aarch64", "board-io"})
            (root / self.CPU_QEMU / "normal/configs/x86_64/beta/qemu.toml").unlink()
            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.validate_suite_catalog(root, checks)

    def test_shared_build_support_routes_all_existing_consumer_groups(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checks = self.make_workspace(root)
            driver = root / self.ARCEOS / "qemu/drivers/payload"
            driver.mkdir(parents=True)
            (driver / "build-aarch64-unknown-none-softfloat.toml").write_text("freestanding = true\n")
            (driver / "qemu-aarch64.toml").write_text("args = []\n")
            checks.extend([
                {"id": "driver", "name": "Driver fixture", "suite": [
                    {"kind": "arceos-qemu", "arch": "aarch64", "group": "drivers"}]},
                {"id": "rust", "name": "Rust fixture", "suite": [
                    {"kind": "arceos-qemu", "arch": "aarch64"}]},
            ])
            support = self.ARCEOS / "common/build-support/src/lib.rs"
            previous = self.ARCEOS / "build-support/src/lib.rs"
            rows = ci_suite.resolve_suite_selections(root, checks, [support.as_posix(), previous.as_posix()])
            self.assertCountEqual(
                [item.template_id for item in rows],
                ["cpu-aarch64", "cpu-x86_64", "board-io", "driver", "rust"],
            )
            self.assertTrue(all(item.source_path == support.as_posix() for item in rows))


class DriverBatchRoutingTests(unittest.TestCase):
    def test_shared_driver_image_routes_members_and_rejects_missing_output_fixture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary)
            suite=root/"tests/system/arceos/qemu/drivers"
            suite.mkdir(parents=True)
            (suite/"build.toml").write_text('freestanding = true\n')
            runtime=suite/"qemu.toml"
            runtime.write_text('[host_pcm_waveform]\nframes=64\n')
            manifest=suite/"suite.toml"
            manifest.write_text('''
schema_version=1
run_order=["combined"]
[batches.combined]
arch="x86_64"
build_config="build.toml"
qemu_config="qemu.toml"
[[batches.combined.tests]]
id="parse"
entry="crate::parse::run"
[[batches.combined.tests]]
id="play"
entry="crate::play::run"
pcm_waveform=true
''')
            checks=[{"id":"driver-fixture","name":"Driver fixture","command":"fixture","suite":[{"kind":"arceos-qemu","arch":"x86_64","group":"drivers"}]}]
            ci_suite.validate_suite_catalog(root,checks)
            rows=ci_suite.resolve_suite_selections(root,checks,["tests/system/arceos/qemu/drivers/src/parse.rs","tests/system/arceos/qemu/drivers/src/play.rs"])
            self.assertEqual(len(rows),1)
            self.assertIn("--test-group drivers --test-case combined",rows[0].command)
            runtime.write_text('args=[]\n')
            with self.assertRaises(ci_suite.SuiteRouteError):ci_suite.validate_suite_catalog(root,checks)


class SystemLayoutMigrationRoutingTests(unittest.TestCase):
    def test_axvisor_board_move_preserves_the_selector_and_one_row(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            axvisor = Path("tests/system/axvisor")
            board = "loongson-3a6000-ll"
            config = Path("smoke") / f"board-{board}.toml"
            current = axvisor / "board" / board / config
            previous = axvisor / "normal" / f"board-{board}" / config
            (root / current).parent.mkdir(parents=True)
            (root / current).write_text("args = []\n")
            (root / current.parent.parent / "build-loongarch64-unknown-none-softfloat.toml").write_text(
                "target = 'loongarch64-unknown-none-softfloat'\n"
            )
            checks = [{"id": "board-smoke", "name": "Board · Smoke", "suite": [
                {"kind": "axvisor-board", "board": board, "cases": ["smoke"]}]}]
            ci_suite.validate_suite_catalog(root, checks)
            rows = ci_suite.resolve_suite_selections(
                root, checks, [previous.as_posix(), current.as_posix()]
            )
            row, = rows
            self.assertEqual(row.template_id, "board-smoke")
            self.assertEqual(row.command, f"cargo xtask axvisor test board --test-case smoke --board {board}")
            self.assertEqual(row.source_path, current.as_posix())
            migrated, = ci_suite.resolve_suite_selections(root, checks, [previous.as_posix()])
            self.assertEqual(migrated.command, row.command)

    def test_manual_board_and_qemu_profiles_are_not_automatic_suite_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            profiles = Path("tests/system/axvisor/qemu/profiles")
            profile = profiles / "qemu-aarch64.toml"
            (root / profiles).mkdir(parents=True)
            # Even with a complete build wrapper, a profile is not a test case.
            (root / profiles / "build-aarch64-unknown-none-softfloat.toml").write_text("features = []\n")
            (root / profile).write_text('args = []\n[axbuild]\nid = "profile-fixture"\n')
            checks = [{"id": "axvisor-qemu", "name": "QEMU fixture", "suite": [
                {"kind": "axvisor-qemu", "arch": "aarch64", "cases": ["profile-fixture"]}]}]
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "missing suite cases"):
                ci_suite.validate_suite_catalog(root, checks)
            self.assertEqual(ci_suite.resolve_suite_selections(root, checks, [
                profile.as_posix(),
                "tests/system/axvisor/profiles/qemu-aarch64.toml",
                "tests/system/arceos/board/loongson-3a6000-ll/http-boot/board-loongson-3a6000-ll.toml",
                "tests/system/arceos/board-loongson-3a6000-ll/http-boot/board-loongson-3a6000-ll.toml",
                "tests/system/starry/nixos/flake.nix",
            ]), [])
            with self.assertRaisesRegex(ci_suite.SuiteRouteError, "not registered in CI"):
                ci_suite.resolve_suite_selections(root, checks, [
                    "tests/system/axvisor/qemu/unregistered/config.toml",
                ])


class ClassifiedStarryRoutingTests(unittest.TestCase):
    def test_preflight_inputs_route_only_their_consumers(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            qemu = Path("tests/system/starry/qemu")
            wrapper = root / qemu / "standard"
            wrapper.mkdir(parents=True)
            (wrapper / "build-aarch64-unknown-none-softfloat.toml").write_text('target="aarch64-unknown-none-softfloat"\n')
            script = qemu / "check.py"
            (root / script).write_text("")
            for case in ("checked", "other"):
                (wrapper / case).mkdir()
                preflight = f'qemu_preflight = ["python3", "{script}"]\n' if case == "checked" else ""
                (wrapper / case / "qemu-aarch64.toml").write_text("args=[]\n" + preflight)
            checks = [{"id": "fixture-arm", "name": "Fixture", "command": "fixture",
                       "suite": [{"kind": "starry-qemu", "arch": "aarch64"}]}]
            for path, case in ((script, "checked"), (qemu / "policy.json", "checked"),
                               (qemu / "standard/other/input.c", "other")):
                with self.subTest(path=path):
                    (root / path).touch()
                    row, = ci_suite.resolve_suite_selections(root, checks, [str(path)])
                    self.assertIn(f"--test-case qemu/{case}", row.command)

    def test_removed_arm_boot_path_routes_to_the_retained_composite(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            wrapper = root / "tests/system/starry/qemu/standard"
            composite = wrapper / "openrc"
            composite.mkdir(parents=True)
            (wrapper / "build-aarch64-unknown-none-softfloat.toml").write_text('target="aarch64-unknown-none-softfloat"\n')
            (composite / "qemu-aarch64.toml").write_text('args=[]\n')
            sibling = wrapper / "independent-probe"
            sibling.mkdir()
            (sibling / "qemu-aarch64.toml").write_text('args=[]\n')
            checks = [{"id": "fixture-arm", "name": "Fixture", "command": "fixture",
                "suite": [{"kind": "starry-qemu", "arch": "aarch64"}]}]
            paths = ["tests/system/starry/qemu/gicv2-boot/qemu-aarch64.toml",
                "tests/system/starry/qemu/standard/gicv2-boot/qemu-aarch64.toml",
                "tests/system/starry/qemu/standard/openrc/qemu-aarch64.toml"]
            rows = ci_suite.resolve_suite_selections(root, checks, paths)
            self.assertEqual(len(rows), 1)
            self.assertIn("--test-case qemu/openrc", rows[0].command)

            # The retired build wrapper, its payload and its launch now have one owner.
            pid1 = wrapper / "pid1"
            pid1.mkdir()
            (pid1 / "qemu-aarch64.toml").write_text('args=[]\n')
            paths = [f"tests/system/starry/qemu/exclusive-affinity/{name}" for name in (
                "build-aarch64-unknown-none-softfloat.toml", "qemu-aarch64.toml", "c/src/main.c",
            )]
            rows = ci_suite.resolve_suite_selections(root, checks, paths)
            self.assertEqual(len(rows), 1)
            self.assertIn("--test-case qemu/pid1", rows[0].command)

    def test_board_wrapper_routes_keep_public_ids_after_layout_moves(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            wrapper = root / "tests/system/starry/board/fixture/probe"
            wrapper.mkdir(parents=True)
            (wrapper / "build-x86_64-unknown-none.toml").write_text('target="x86_64-unknown-none"\n')
            (wrapper / "board-fixture.toml").write_text('board_type="Fixture"\n')
            checks = [{"id": "fixture-board", "name": "Fixture", "command": "fixture",
                "suite": [{"kind": "starry-board", "board": "fixture", "cases": ["board-fixture/probe"]}]}]
            ci_suite.validate_suite_catalog(root, checks)
            for path in ["board-fixture/probe", "board/fixture/probe"]:
                rows = ci_suite.resolve_suite_selections(root, checks, [f"tests/system/starry/{path}/board-fixture.toml"])
                self.assertEqual(len(rows), 1)
                self.assertIn("--test-case board-fixture/probe", rows[0].command)

    def test_classified_project_routes_old_and_new_paths_to_one_selection(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            wrapper = root / "tests/system/starry/qemu/standard"
            project = wrapper / "system/memory/buffer-check"
            project.mkdir(parents=True)
            (wrapper / "build-x86_64-unknown-none.toml").write_text('target="x86_64-unknown-none"\n')
            (wrapper / "system/qemu-x86_64.toml").write_text('test_commands=["exec runner"]\n')
            (project / "CMakeLists.txt").write_text('add_executable(buffer-check src/main.c)\n')
            (project / "vendor").mkdir()
            (project / "vendor/CMakeLists.txt").write_text('project(dependency C)\n')
            checks = [{"id": "fixture-starry", "name": "Fixture", "command": "fixture",
                "suite": [{"kind": "starry-qemu", "arch": "x86_64"}]}]
            ci_suite.validate_suite_catalog(root, checks)
            selections = ci_suite.resolve_suite_selections(root, checks, [
                "tests/system/starry/qemu/standard/system/memory/buffer-check/src/main.c",
                "tests/system/starry/qemu/system/buffer-check/src/main.c",
                "tests/system/starry/qemu/standard/system/memory/buffer-check/vendor/source.c",
            ])
            self.assertEqual(len(selections), 1)
            self.assertIn("--test-case qemu/buffer-check", selections[0].command)

    def test_shared_c_project_also_routes_the_board_that_builds_its_source(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            suite = root / "tests/system/starry"
            wrapper = suite / "qemu/standard"
            project = wrapper / "system/devices/device-check"
            (project / "src").mkdir(parents=True)
            (project / "src/main.c").write_text("fixture")
            (project / "CMakeLists.txt").write_text("project(device-check C)\n")
            (wrapper / "build-aarch64-unknown-none-softfloat.toml").write_text('target="aarch64-unknown-none-softfloat"\n')
            (wrapper / "system/qemu-aarch64.toml").write_text('test_commands=["exec runner"]\n')
            board = suite / "board/fixture"
            case = board / "probe"
            (case / "c").mkdir(parents=True)
            (board / "build-aarch64-unknown-none-softfloat.toml").write_text('target="aarch64-unknown-none-softfloat"\n')
            (case / "board-fixture.toml").write_text('board_type="Fixture"\n')
            (case / "c/CMakeLists.txt").write_text('add_executable(check ../../../../qemu/standard/system/devices/device-check/src/main.c)\n')
            checks = [
                {"id": "fixture-qemu", "name": "Fixture", "command": "fixture", "suite": [{"kind": "starry-qemu", "arch": "aarch64"}]},
                {"id": "fixture-board", "name": "Fixture", "command": "fixture", "suite": [{"kind": "starry-board", "board": "fixture"}]},
            ]
            rows = ci_suite.resolve_suite_selections(root, checks, ["tests/system/starry/qemu/standard/system/devices/device-check/src/main.c"])
            self.assertEqual({row.template_id for row in rows}, {"fixture-qemu", "fixture-board"})
            self.assertTrue(any("--test-case probe" in row.command for row in rows))

    def test_common_network_sources_route_only_to_registered_board_consumers(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            wrapper = root / "tests/system/starry/board/fixture"
            case = wrapper / "probe"
            case.mkdir(parents=True)
            (wrapper / "build-aarch64-unknown-none-softfloat.toml").write_text('target="aarch64-unknown-none-softfloat"\n')
            (case / "board-fixture.toml").write_text('board_type="Fixture"\n')
            checks = [{"id": "fixture-board", "name": "Fixture", "command": "fixture",
                "suite": [{"kind": "starry-board", "board": "fixture"}]}]
            source = "tests/system/starry/common/network/upload.c"
            (root / source).parent.mkdir(parents=True)
            (root / source).write_text("fixture")
            selections = ci_suite.resolve_suite_selections(root, checks, [source])
            self.assertEqual({item.template_id for item in selections}, {"fixture-board"})

class ExplicitAxvisorCheckRoutingTests(unittest.TestCase):
    def test_complete_runtime_boot_group_keeps_ids_and_routes_prerequisites(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            group = root / 'tests/system/axvisor/qemu/aarch64/fixture'
            group.mkdir(parents=True)
            (group / 'build-aarch64-unknown-none-softfloat.toml').write_text(
                "target='aarch64-unknown-none-softfloat'\n")
            identity = 'qemu/aarch64/fixture'
            manifest = group / 'boot-group.toml'
            manifest.write_text(f"id='{identity}'\ntimeout=90\ncases=['first/qemu-aarch64.toml','second/qemu-aarch64.toml']\n")
            for name in ('first', 'second'):
                directory = group / name
                directory.mkdir()
                (directory / 'qemu-aarch64.toml').write_text(
                    f"args=[]\ntimeout=30\n[[shell_check_steps]]\nshell_cmd='check'\nsuccess_regex=['PASS']\n"
                    f"[axbuild]\nid='{identity}/{name}'\nrequires=['../prepare.toml']\n")
            prerequisite = group / 'prepare.toml'
            prerequisite.write_text("timeout=10\n[[shell_check_steps]]\nshell_cmd='prepare'\n")
            checks = [{'id': 'fixture', 'name': 'Fixture', 'command': 'fixture',
                       'suite': [{'kind': 'axvisor-qemu', 'arch': 'aarch64', 'cases': [identity]}]}]
            ci_suite.validate_suite_catalog(root, checks)
            for changed in (manifest, prerequisite):
                rows = ci_suite.resolve_suite_selections(root, checks, [changed.relative_to(root).as_posix()])
                self.assertEqual(len(rows), 1)
                self.assertIn(identity + '/first,' + identity + '/second', rows[0].command)
            # Missing membership must fail catalog validation, rather than run a second boot.
            manifest.write_text(f"id='{identity}'\ntimeout=90\ncases=['first/qemu-aarch64.toml']\n")
            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.validate_suite_catalog(root, checks)

    def test_member_registration_preserves_one_boot_and_excludes_manual_checks(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            group = root / 'tests/system/axvisor/qemu/aarch64/fixture'
            (group / 'tests').mkdir(parents=True)
            build = group / 'build-aarch64-unknown-none-softfloat.toml'
            build.write_text("target='aarch64-unknown-none-softfloat'\n")
            runtime = group / 'qemu-aarch64.toml'
            runtime.write_text("args=[]\n[axbuild]\nchecks=['tests/first.toml','tests/second.toml','tests/manual.toml']\n")
            for name in ('first', 'second', 'manual'):
                (group / f'tests/{name}.toml').write_text("[[shell_check_steps]]\nshell_cmd='true'\n")
            identity = 'qemu/aarch64/fixture'
            registration = {'kind': 'axvisor-qemu', 'arch': 'aarch64',
                            'cases': [identity + '/first', identity + '/second']}
            checks = [{'id': 'fixture', 'name': 'Fixture', 'command': 'fixture', 'suite': [registration]}]
            ci_suite.validate_suite_catalog(root, checks)
            rows = ci_suite.resolve_suite_selections(root, checks, [build.relative_to(root).as_posix()])
            self.assertEqual(len(rows), 1)
            self.assertIn('--test-case ' + identity + '/first,' + identity + '/second', rows[0].command)
            self.assertNotIn('/manual', rows[0].command)
            self.assertNotIn('--test-group', rows[0].command)
            old_build = 'tests/system/axvisor/normal/qemu/aarch64/fixture/' + build.name
            migrated = ci_suite.resolve_suite_selections(root, checks, [old_build])
            self.assertEqual([row.command for row in migrated], [row.command for row in rows])
            first = group / 'tests/first.toml'
            rows = ci_suite.resolve_suite_selections(root, checks, [first.relative_to(root).as_posix()])
            self.assertEqual(len(rows), 1)
            self.assertTrue(rows[0].command.endswith(identity + '/first'))
            registration['cases'] = [identity]
            ci_suite.validate_suite_catalog(root, checks)
            rows = ci_suite.resolve_suite_selections(root, checks, [build.relative_to(root).as_posix()])
            self.assertEqual(len(rows), 1)
            self.assertIn(identity + '/manual', rows[0].command)
            registration['cases'] = [identity + '/missing']
            with self.assertRaises(ci_suite.SuiteRouteError):
                ci_suite.validate_suite_catalog(root, checks)

    def test_declared_ids_and_shared_inputs_route_every_registered_consumer(self):
        import os
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            shared = root / 'tests/system/axvisor/common'
            shared.mkdir(parents=True)
            guest = shared / 'guest.toml'
            guest.write_text('[base]\nid=1\n')
            probe = shared / 'probe.py'
            probe.write_text('# fixture\n')
            preparation = shared / 'enter.toml'
            preparation.write_text("[[shell_check_steps]]\nshell_cmd='prepare'\n")
            checks = []
            for identity in ('behavior-a', 'behavior-b'):
                group = root / 'tests/system/axvisor/qemu/aarch64' / identity
                (group / 'operation').mkdir(parents=True)
                (group / 'build-aarch64-unknown-none-softfloat.toml').write_text(
                    "target='aarch64-unknown-none-softfloat'\nvm_configs=['tests/system/axvisor/common/guest.toml']\n")
                (group / 'qemu-aarch64.toml').write_text(
                    f"args=[]\nuefi=false\nfail_regex=[]\n[axbuild]\nid='{identity}'\nchecks=['operation/test.toml']\n")
                relative = os.path.relpath(probe, group / 'operation')
                (group / 'operation/test.toml').write_text(f"requires=['{os.path.relpath(preparation, group / 'operation')}']\n[host_http_probe]\nprobe_script='{relative}'\n")
                checks.append({'id': identity, 'name': identity, 'command': 'fixture', 'suite': [
                    {'kind': 'axvisor-qemu', 'arch': 'aarch64', 'cases': [identity]}]})
            ci_suite.validate_suite_catalog(root, checks)
            for source in (guest, probe, preparation):
                rows = ci_suite.resolve_suite_selections(root, checks, [source.relative_to(root).as_posix()])
                self.assertEqual({row.template_id for row in rows}, {'behavior-a', 'behavior-b'})


class Riscv32SuitePathTests(unittest.TestCase):
    def test_riscv32_paths_resolve_to_the_riscv32_arch(self) -> None:
        for path, expected in (
            ("tests/system/arceos/qemu/rust/qemu-riscv32.toml", {"riscv32"}),
            (
                "tests/system/arceos/qemu/rust/build-riscv32imac-unknown-none-elf.toml",
                {"riscv32"},
            ),
            ("tools/targets/std/pie/riscv32gc-unknown-linux-musl.json", {"riscv32"}),
        ):
            with self.subTest(path=path):
                self.assertEqual(ci_suite._arches_for_path(Path(path)), expected)


if __name__ == "__main__":
    unittest.main()
