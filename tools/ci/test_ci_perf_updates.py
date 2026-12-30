#!/usr/bin/env python3

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).parent))
import ci_perf_updates


def write_report(directory: Path, name: str, payload: object) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / name).write_text(json.dumps(payload), encoding="utf-8")


def metric(name: str, value: object = 1.0, unit: str = "ms") -> dict[str, object]:
    return {"name": name, "unit": unit, "value": value}


def report_matrix(
    *check_ids: str,
    performance_report: bool = True,
) -> str:
    return json.dumps(
        {
            "include": [
                {"id": check_id, "performance_report": performance_report}
                for check_id in check_ids
            ]
        }
    )


def paired_metrics(
    case: str, *, linux_unit: str = "ops/s"
) -> list[dict[str, object]]:
    return [
        metric(f"{case}/score", 20.0, "ops/s"),
        metric(f"linux/{case}/score", 10.0, linux_unit),
    ]


def write_plan_fixture(
    root: Path,
) -> tuple[dict[str, Path], list[tuple[str, Path]], list[str]]:
    reports = root / "reports"
    directories = {
        source: reports / source for source in ("arceos", "axvisor", "starry")
    }
    write_report(directories["arceos"], "arceos-check.json", [metric("arceos-score")])
    write_report(
        directories["axvisor"],
        "axvisor-check.json",
        [metric("axvisor-score", 2.0, "cycles")],
    )
    write_report(directories["starry"], "starry-qemu.json", paired_metrics("qemu"))
    write_report(directories["starry"], "starry-board.json", paired_metrics("board"))
    return (
        directories,
        [(source, directory) for source, directory in directories.items()],
        [
            f"arceos={report_matrix('arceos-check')}",
            f"axvisor={report_matrix('axvisor-check')}",
            f"starry={report_matrix('starry-qemu')}",
            f"starry={report_matrix('starry-board')}",
        ],
    )


def plan_args(
    sources: list[tuple[str, Path]],
    matrices: list[str],
    output_dir: Path,
    output_file: Path,
) -> list[str]:
    args = [
        "--output-dir",
        str(output_dir),
        "--output-file",
        str(output_file),
    ]
    for source, reports_dir in sources:
        args += ["--source", f"{source}={reports_dir}"]
    for matrix_entry in matrices:
        args += ["--expected-matrix", matrix_entry]
    return args


class PerformanceUpdateCollectionTests(unittest.TestCase):
    def test_no_included_sources_is_an_empty_update(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            results = ci_perf_updates.collect_updates([], Path(temporary) / "updates")
            self.assertEqual(results, [])

    def test_missing_sources_are_empty_and_do_not_create_bridge_files(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            output = root / "updates"
            results = ci_perf_updates.collect_updates(
                [("axvisor", root / "missing"), ("starry", root / "also-missing")],
                output,
            )

            self.assertEqual([result.count for result in results], [0, 0])
            self.assertEqual(list(output.glob("*.json")), [])

    def test_reports_are_sorted_and_sources_remain_isolated(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            axvisor = root / "axvisor"
            starry = root / "starry"
            write_report(axvisor, "z.json", [{"name": "z", "unit": "cycles", "value": 2}])
            write_report(axvisor, "a.json", [{"name": "a", "unit": "cycles", "value": 1}])
            write_report(starry, "one.json", [{"name": "s", "unit": "MiB/s", "value": 3}])

            results = ci_perf_updates.collect_updates(
                [("axvisor", axvisor), ("starry", starry)], root / "updates"
            )

            self.assertEqual([result.count for result in results], [2, 1])
            self.assertEqual(
                [item["name"] for item in json.loads((root / "updates/axvisor.json").read_text())],
                ["a", "z"],
            )
            self.assertEqual(
                json.loads((root / "updates/starry.json").read_text())[0]["name"], "s"
            )

    def test_malformed_report_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            reports = root / "reports"
            reports.mkdir()
            (reports / "broken.json").write_text("{", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "invalid performance report"):
                ci_perf_updates.load_report_metrics(reports)

            (reports / "broken.json").unlink()
            write_report(reports, "object.json", {"name": "bad"})
            with self.assertRaisesRegex(ValueError, "must contain a JSON array"):
                ci_perf_updates.load_report_metrics(reports)

    def test_metric_shape_is_checked_before_upload(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            reports = Path(temporary) / "reports"
            for payload in (
                [metric("x", "1", "cycles")],
                [metric("x", float("nan"), "cycles")],
                [metric("x", 1, "cycles"), metric("x", 2, "cycles")],
            ):
                with self.subTest(payload=payload):
                    write_report(reports, "bad.json", payload)
                    with self.assertRaises(ValueError):
                        ci_perf_updates.load_report_metrics(reports)

    def test_source_names_and_duplicates_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with self.assertRaises(ValueError):
                ci_perf_updates.collect_updates([("../axvisor", root)], root / "updates")
            with self.assertRaises(ValueError):
                ci_perf_updates.collect_updates(
                    [("axvisor", root), ("axvisor", root)], root / "updates"
                )

    def test_main_writes_workflow_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            reports = root / "reports"
            write_report(reports, "one.json", [{"name": "x", "unit": "cycles", "value": 1}])
            output = root / "github-output"
            with mock.patch.dict(os.environ, {"GITHUB_OUTPUT": str(output)}, clear=False):
                self.assertEqual(
                    ci_perf_updates.main(
                        ["--output-dir", str(root / "updates"), "--source", f"axvisor={reports}"]
                    ),
                    0,
                )
            workflow_output = output.read_text(encoding="utf-8")
            self.assertIn("has_updates=true", workflow_output)
            self.assertIn("date=", workflow_output)
            self.assertIn('counts={"axvisor":1}', workflow_output)

    def test_expected_matrix_collects_plan_and_star_pairs(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            _, sources, matrices = write_plan_fixture(root)
            output = root / "updates"
            output_file = root / "github-output"

            self.assertEqual(
                ci_perf_updates.main(
                    plan_args(sources, matrices, output, output_file)
                ),
                0,
            )

            self.assertEqual(
                {path.name for path in output.glob("*.json")},
                {"arceos.json", "axvisor.json", "starry.json"},
            )
            starry_metrics = json.loads(
                (output / "starry.json").read_text(encoding="utf-8")
            )
            self.assertEqual(
                {item["name"] for item in starry_metrics},
                {
                    "qemu/score",
                    "linux/qemu/score",
                    "board/score",
                    "linux/board/score",
                },
            )
            self.assertIn(
                'counts={"arceos":1,"axvisor":1,"starry":4}',
                output_file.read_text(encoding="utf-8"),
            )

    def test_expected_matrix_rejects_invalid_reports_without_writing(self) -> None:
        scenarios = {
            "missing": lambda d: (d["starry"] / "starry-board.json").unlink(),
            "extra": lambda d: write_report(
                d["arceos"], "extra.json", [metric("extra")]
            ),
            "wrong-source": lambda d: (
                (d["starry"] / "starry-board.json").unlink(),
                write_report(
                    d["arceos"], "starry-board.json", paired_metrics("board")
                ),
            ),
            "empty": lambda d: write_report(d["axvisor"], "axvisor-check.json", []),
            "duplicate": lambda d: write_report(
                d["arceos"],
                "arceos-check.json",
                [metric("dup", 1), metric("dup", 2)],
            ),
            "non-finite": lambda d: write_report(
                d["axvisor"],
                "axvisor-check.json",
                [metric("bad", float("inf"))],
            ),
            "pair-missing": lambda d: write_report(
                d["starry"],
                "starry-qemu.json",
                [
                    metric("qemu/score", 1, "ops/s"),
                    metric("linux/other/score", 2, "ops/s"),
                ],
            ),
            "pair-unit": lambda d: write_report(
                d["starry"],
                "starry-qemu.json",
                paired_metrics("qemu", linux_unit="ms"),
            ),
            "invalid-json": lambda d: (d["starry"] / "starry-board.json").write_text(
                "{", encoding="utf-8"
            ),
        }
        for scenario, mutate in scenarios.items():
            with self.subTest(scenario=scenario), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                directories, sources, matrices = write_plan_fixture(root)
                mutate(directories)
                output = root / "updates"
                output_file = root / "github-output"
                with redirect_stderr(io.StringIO()):
                    status = ci_perf_updates.main(
                        plan_args(sources, matrices, output, output_file)
                    )
                self.assertEqual(status, 1)
                self.assertFalse(output.exists())
                self.assertFalse(output_file.exists())

    def test_expected_matrix_rejects_source_coverage_gaps(self) -> None:
        for gap in ("planned-source-missing", "collected-source-extra"):
            with self.subTest(gap=gap), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                _, sources, matrices = write_plan_fixture(root)
                if gap == "planned-source-missing":
                    sources = [item for item in sources if item[0] != "starry"]
                else:
                    orphan = root / "orphan"
                    write_report(orphan, "orphan.json", [metric("orphan")])
                    sources.append(("orphan", orphan))
                output = root / "updates"
                output_file = root / "github-output"
                with redirect_stderr(io.StringIO()):
                    status = ci_perf_updates.main(
                        plan_args(sources, matrices, output, output_file)
                    )
                self.assertEqual(status, 1)
                self.assertFalse(output.exists())
                self.assertFalse(output_file.exists())

    def test_expected_matrix_rejects_invalid_plans_without_writing(self) -> None:
        scenarios = {
            "empty": lambda items: [f"arceos={report_matrix()}", *items[1:]],
            "invalid-json": lambda items: ["arceos={", *items[1:]],
            "duplicate-id": lambda items: [
                *items,
                f"starry={report_matrix('arceos-check')}",
            ],
            "not-performance": lambda items: [
                f"arceos={report_matrix('arceos-check', performance_report=False)}",
                *items[1:],
            ],
        }
        for scenario, mutate in scenarios.items():
            with self.subTest(scenario=scenario), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                _, sources, matrices = write_plan_fixture(root)
                output = root / "updates"
                output_file = root / "github-output"
                with redirect_stderr(io.StringIO()):
                    status = ci_perf_updates.main(
                        plan_args(sources, mutate(matrices), output, output_file)
                    )
                self.assertEqual(status, 1)
                self.assertFalse(output.exists())
                self.assertFalse(output_file.exists())


if __name__ == "__main__":
    unittest.main()
