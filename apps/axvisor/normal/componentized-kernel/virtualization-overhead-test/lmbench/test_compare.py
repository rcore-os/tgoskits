#!/usr/bin/env python3
"""Regression tests for the LMBench comparison contract."""

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from decimal import Decimal
from pathlib import Path


MODULE_PATH = Path(__file__).with_name("compare.py")
SPEC = importlib.util.spec_from_file_location("lmbench_compare", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"Unable to load {MODULE_PATH}")
compare = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(compare)


class LmbenchComparisonTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp_dir.cleanup)
        self.root = Path(self.temp_dir.name)
        self.metadata = {
            "run_id": "test-01",
            "mode": "native",
            "rounds": "10",
            "enough_us": "100000",
            "cpu_online": "0-7",
            "root_partuuid": "root-id",
            "kernel": "Linux test",
            "libc": "glibc 2.35",
            "tools_sha256": "tools",
            "suite_sha256": "suite",
            "timing_overhead_us": "123",
            "loop_overhead_us": "4.5",
            "frequency_before_khz": "1800000,2256000,2256000",
            "frequency_after_khz": "1800000,2256000,2256000",
        }

    def write_pair(self, native_metadata=None, guest_metadata=None, rows=None):
        native = dict(self.metadata)
        guest = dict(self.metadata)
        guest["mode"] = "guest"
        native.update(native_metadata or {})
        guest.update(guest_metadata or {})
        rows = rows or self.rows()
        paths = []
        for name, metadata in (("native", native), ("guest", guest)):
            path = self.root / f"{name}.tsv"
            path.write_text(
                "".join(f"# {key}={value}\n" for key, value in metadata.items())
                + "round\tmetric\tunit\tvalue\telapsed_ms\n"
                + rows
                + "# status=complete\n",
                encoding="utf-8",
            )
            paths.append(path)
        return paths

    @staticmethod
    def rows():
        return "".join(
            f"{round_number}\t{metric}\t{unit}\t1.0\t10\n"
            for metric, unit in sorted(compare.EXPECTED_SAMPLES)
            for round_number in range(1, 11)
        )

    def test_complete_measurements_are_accepted(self):
        native_path, guest_path = self.write_pair()
        native_meta, native = compare.read_samples(native_path, "native")
        guest_meta, guest = compare.read_samples(guest_path, "guest")
        compare.verify_conditions(native_meta, guest_meta)
        self.assertEqual(native.keys(), compare.EXPECTED_SAMPLES)
        self.assertEqual(guest.keys(), compare.EXPECTED_SAMPLES)
        self.assertIn(("context-switch-8", "us"), native)
        self.assertEqual(len(list(compare.compare(native, guest))), 23)

    def test_only_ten_round_median_is_accepted(self):
        settings = {"rounds": "3", "enough_us": "1000000"}
        short = "".join(line for line in self.rows().splitlines(keepends=True)
                        if int(line.split("\t", 1)[0]) <= 3)
        paths = self.write_pair(settings, settings, short)
        for path, mode in zip(paths, ("native", "guest")):
            with self.assertRaisesRegex(ValueError, "sampling settings"):
                compare.read_samples(path, mode)

        native, guest = self.write_pair()
        guest.write_text(guest.read_text().replace("1\tsyscall-null\tus\t1.0\t",
                                                   "1\tsyscall-null\tus\t2.0\t"))
        command = [sys.executable, str(MODULE_PATH), str(native), str(guest)]
        report_path = self.root / "comparison-median.tsv"
        rejected = subprocess.run([*command, "--mean"], capture_output=True, text=True)
        self.assertEqual(rejected.returncode, 2)
        self.assertFalse(report_path.exists())
        # One outlier would fail the 5% limit under an arithmetic mean.
        result = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = report_path.read_text()
        self.assertIn("syscall-null\tus\t1.000000\t1.000000\t0.00\tPASS", report)

    def test_unrounded_limit_for_latency_and_bandwidth(self):
        for unit, value, verdict in (
            ("us", "1.05", "PASS"), ("us", "1.05001", "FAIL"),
            ("MB/s", "0.95", "PASS"), ("MB/s", "0.94999", "FAIL"),
        ):
            with self.subTest(unit=unit, value=value):
                key = ("example", unit)
                native = {key: {1: Decimal(1)}}
                guest = {key: {1: Decimal(value)}}
                self.assertEqual(next(compare.compare(native, guest))[-1], verdict)

    def test_host_fixed_guest_matches_native_measured_frequencies(self):
        native_path, guest_path = self.write_pair(
            native_metadata={"frequency_mode": "linux_cpufreq"},
            guest_metadata={"frequency_mode": "host_fixed"},
        )
        native_meta, _ = compare.read_samples(native_path, "native")
        guest_meta, _ = compare.read_samples(guest_path, "guest")
        compare.verify_conditions(native_meta, guest_meta)

        native_path, guest_path = self.write_pair(
            native_metadata={"frequency_mode": "linux_cpufreq"},
            guest_metadata={
                "frequency_mode": "host_fixed",
                "frequency_before_khz": "408000,816000,816000",
                "frequency_after_khz": "408000,816000,816000",
            },
        )
        native_meta, _ = compare.read_samples(native_path, "native")
        guest_meta, _ = compare.read_samples(guest_path, "guest")
        with self.assertRaisesRegex(ValueError, "frequency"):
            compare.verify_conditions(native_meta, guest_meta)

        native_path, guest_path = self.write_pair(
            native_metadata={"frequency_mode": "linux_cpufreq"},
            guest_metadata={"frequency_mode": "guessed"},
        )
        native_meta, _ = compare.read_samples(native_path, "native")
        guest_meta, _ = compare.read_samples(guest_path, "guest")
        with self.assertRaisesRegex(ValueError, "frequency modes"):
            compare.verify_conditions(native_meta, guest_meta)

    def test_calibration_values_may_differ_between_sides(self):
        native_path, guest_path = self.write_pair(
            native_metadata={"timing_overhead_us": "0", "loop_overhead_us": "0.00000030"},
            guest_metadata={"timing_overhead_us": "0", "loop_overhead_us": "0.00000025"},
        )
        native_meta, _ = compare.read_samples(native_path, "native")
        guest_meta, _ = compare.read_samples(guest_path, "guest")
        compare.verify_conditions(native_meta, guest_meta)
        self.assertEqual(native_meta["loop_overhead_us"], "0.00000030")
        self.assertEqual(guest_meta["loop_overhead_us"], "0.00000025")

    def test_invalid_calibration_is_rejected(self):
        native_path, _ = self.write_pair(
            native_metadata={"loop_overhead_us": "0"}
        )
        with self.assertRaisesRegex(ValueError, "calibration"):
            compare.read_samples(native_path, "native")
        native_path, _ = self.write_pair(
            native_metadata={"timing_overhead_us": "not-a-number"}
        )
        with self.assertRaisesRegex(ValueError, "calibration"):
            compare.read_samples(native_path, "native")
        native_path, _ = self.write_pair(native_metadata={"loop_overhead_us": ""})
        with self.assertRaises(ValueError):
            compare.read_samples(native_path, "native")

    def test_missing_measurement_is_rejected(self):
        rows = self.rows().replace("".join(f"{round_number}\tsyscall-null\tus\t1.0\t10\n" for round_number in range(1, 11)), "")
        native_path, guest_path = self.write_pair(rows=rows)
        with self.assertRaises(ValueError):
            compare.read_samples(native_path, "native")
        with self.assertRaises(ValueError):
            compare.read_samples(guest_path, "guest")

    def test_legacy_suite_with_two_process_switch_is_rejected(self):
        rows = self.rows() + "".join(
            f"{round_number}\tcontext-switch\tus\t1.0\t10\n"
            for round_number in range(1, 11)
        )
        native_path, _ = self.write_pair(rows=rows)
        with self.assertRaisesRegex(ValueError, "extra"):
            compare.read_samples(native_path, "native")


if __name__ == "__main__":
    unittest.main()
