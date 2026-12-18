#!/usr/bin/env python3
"""Regression tests for the LMBench comparison contract."""

import importlib.util
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = (
    Path(__file__).parents[2]
    / "apps/axvisor/normal/componentized-kernel/virtualization-overhead-test/lmbench/compare.py"
)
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
        self.assertEqual(len(list(compare.compare(native, guest))), 24)

    def test_calibration_mismatch_is_rejected(self):
        native_path, guest_path = self.write_pair(
            guest_metadata={"timing_overhead_us": "124"}
        )
        native_meta, _ = compare.read_samples(native_path, "native")
        guest_meta, _ = compare.read_samples(guest_path, "guest")
        with self.assertRaisesRegex(ValueError, "timing_overhead_us"):
            compare.verify_conditions(native_meta, guest_meta)

    def test_missing_measurement_is_rejected(self):
        rows = self.rows().replace("".join(f"{round_number}\tsyscall-null\tus\t1.0\t10\n" for round_number in range(1, 11)), "")
        native_path, guest_path = self.write_pair(rows=rows)
        with self.assertRaises(ValueError):
            compare.read_samples(native_path, "native")
        with self.assertRaises(ValueError):
            compare.read_samples(guest_path, "guest")

    def test_extra_measurement_is_rejected(self):
        rows = self.rows() + "".join(f"{round_number}\tunknown\tus\t1.0\t10\n" for round_number in range(1, 11))
        native_path, _ = self.write_pair(rows=rows)
        with self.assertRaisesRegex(ValueError, "extra"):
            compare.read_samples(native_path, "native")


if __name__ == "__main__":
    unittest.main()
