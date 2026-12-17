#!/usr/bin/env python3

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("ci_perf_dashboard.py")
SPEC = importlib.util.spec_from_file_location("ci_perf_dashboard", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_perf_dashboard = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_perf_dashboard)


class LoadMetricsTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write(self, payload: object) -> Path:
        path = self.root / "metrics.json"
        path.write_text(json.dumps(payload), encoding="utf-8")
        return path

    def test_load_metrics_returns_the_stored_array(self) -> None:
        metrics = [
            {"name": "vcpu-perf/blocks_per_second", "unit": "blocks/s", "value": 1.5},
            {"name": "sysbench/cpu-1", "unit": "events/s", "value": 2},
            {
                "name": "virtio-net-iperf3/forward/throughput",
                "unit": "Gbps",
                "value": 0.495,
                "verified": True,
            },
        ]
        self.assertEqual(ci_perf_dashboard.load_metrics(self.write(metrics)), metrics)

    def test_load_metrics_rejects_unusable_payloads(self) -> None:
        for payload in (
            [],
            {},
            ["not-a-metric"],
            [{"unit": "ns", "value": 1.0}],
            [{"name": "", "unit": "ns", "value": 1.0}],
            [{"name": "m", "value": 1.0}],
            [{"name": "m", "unit": "ns", "value": "1.0"}],
            [{"name": "m", "unit": "ns", "value": True}],
        ):
            with self.subTest(payload=payload):
                with self.assertRaises(ValueError):
                    ci_perf_dashboard.load_metrics(self.write(payload))

    def test_load_metrics_rejects_unverified_iperf3_metrics(self) -> None:
        base = {
            "name": "virtio-net-iperf3/forward/throughput",
            "unit": "Gbps",
            "value": 0.495,
        }
        for verified in (None, False, "true"):
            metric = dict(base)
            if verified is not None:
                metric["verified"] = verified
            with self.subTest(verified=verified):
                with self.assertRaisesRegex(ValueError, "unverified iperf3 metric"):
                    ci_perf_dashboard.load_metrics(self.write([metric]))


class LoadHistoryTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write(self, payload: object) -> Path:
        path = self.root / "history.json"
        path.write_text(json.dumps(payload), encoding="utf-8")
        return path

    def test_missing_file_is_an_empty_history(self) -> None:
        self.assertEqual(ci_perf_dashboard.load_history(self.root / "absent.json"), {})

    def test_legacy_array_is_read_as_axvisor_history(self) -> None:
        entry = {"date": "2026-09-16", "revision": "legacy", "metrics": []}
        self.assertEqual(
            ci_perf_dashboard.load_history(self.write([entry])), {"axvisor": [entry]}
        )

    def test_source_object_is_read_as_is(self) -> None:
        history = {"axvisor": [], "starry": [{"date": "2026-10-27"}]}
        self.assertEqual(ci_perf_dashboard.load_history(self.write(history)), history)

    def test_invalid_history_shapes_are_rejected(self) -> None:
        for payload in ("text", 7, {"axvisor": {}}):
            with self.subTest(payload=payload):
                with self.assertRaises(ValueError):
                    ci_perf_dashboard.load_history(self.write(payload))

    def test_unverified_iperf3_history_remains_readable(self) -> None:
        entry = {
            "date": "2026-09-16",
            "revision": "legacy",
            "metrics": [
                {
                    "name": "virtio-net-iperf3/forward/throughput",
                    "unit": "Gbps",
                    "value": 0.495,
                }
            ],
        }
        self.assertEqual(
            ci_perf_dashboard.load_history(self.write([entry])), {"axvisor": [entry]}
        )


class UpdateHistoryTests(unittest.TestCase):
    def test_same_date_and_revision_replaces_and_sorts(self) -> None:
        metrics = [{"name": "vcpu-perf/blocks", "unit": "blocks/s", "value": 1.0}]
        history = ci_perf_dashboard.update_history([], "2026-09-17", "rev1", metrics)
        partial = [{"name": "vcpu-perf/blocks", "unit": "blocks/s", "value": 2.0}]
        history = ci_perf_dashboard.update_history(
            history, "2026-09-18", "rev2", partial
        )
        # Re-running the same nightly replaces instead of appending.
        history = ci_perf_dashboard.update_history(
            history, "2026-09-18", "rev2", partial
        )
        # An older nightly inserted later still sorts first.
        history = ci_perf_dashboard.update_history(
            history, "2026-09-16", "rev0", metrics
        )

        self.assertEqual(
            [entry["date"] for entry in history],
            ["2026-09-16", "2026-09-17", "2026-09-18"],
        )
        self.assertEqual(len(history[2]["metrics"]), 1)
        self.assertNotIn("run_id", history[0])

    def test_multi_source_update_keeps_the_other_source(self) -> None:
        history = ci_perf_dashboard.update_history(
            {},
            "2026-09-20",
            "ax-rev",
            [{"name": "vcpu-perf/blocks", "unit": "blocks/s", "value": 1.0}],
            "axvisor",
        )
        history = ci_perf_dashboard.update_history(
            history,
            "2026-09-21",
            "starry-rev",
            [{"name": "wakeup/p50", "unit": "ns", "value": 2.0}],
            "starry",
        )

        self.assertIsInstance(history, dict)
        self.assertEqual(
            [entry["revision"] for entry in history["axvisor"]], ["ax-rev"]
        )
        self.assertEqual(
            [entry["revision"] for entry in history["starry"]], ["starry-rev"]
        )

    def test_legacy_list_bootstrap_for_starry(self) -> None:
        legacy_entry = {
            "date": "2026-09-16",
            "revision": "legacy-rev",
            "metrics": [
                {"name": "vcpu-perf/blocks", "unit": "blocks/s", "value": 1.0},
            ],
        }
        starry_metrics = [{"name": "wakeup/p50", "unit": "ns", "value": 2.0}]

        history = ci_perf_dashboard.update_history(
            [legacy_entry], "2026-09-20", "starry-rev", starry_metrics, "starry"
        )

        self.assertIsInstance(history, dict)
        self.assertEqual(history["axvisor"], [legacy_entry])
        self.assertEqual(
            history["starry"],
            [
                {
                    "date": "2026-09-20",
                    "revision": "starry-rev",
                    "metrics": starry_metrics,
                }
            ],
        )

    def test_run_id_is_recorded_only_when_provided(self) -> None:
        metrics = [{"name": "sysbench/cpu-1", "unit": "events/s", "value": 1.0}]

        with_run = ci_perf_dashboard.update_history(
            {}, "2026-10-27", "rev", metrics, "starry", "123456"
        )
        without_run = ci_perf_dashboard.update_history(
            {}, "2026-10-27", "rev", metrics, "starry"
        )
        empty_run = ci_perf_dashboard.update_history(
            {}, "2026-10-27", "rev", metrics, "starry", ""
        )
        single = ci_perf_dashboard.update_history(
            [], "2026-10-27", "rev", metrics, run_id="123456"
        )

        self.assertEqual(with_run["starry"][0]["run_id"], "123456")
        self.assertNotIn("run_id", without_run["starry"][0])
        self.assertNotIn("run_id", empty_run["starry"][0])
        self.assertEqual(single[0]["run_id"], "123456")
        # The run id sits between the revision and the metrics so a stored entry
        # stays readable in the JSON file.
        self.assertEqual(
            list(single[0]), ["date", "revision", "run_id", "metrics"]
        )

    def test_source_is_required_for_multi_source_history(self) -> None:
        with self.assertRaises(ValueError):
            ci_perf_dashboard.update_history(
                {"axvisor": []}, "2026-09-20", "rev", [], None
            )

    def test_empty_source_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            ci_perf_dashboard.update_history({}, "2026-09-20", "rev", [], "")

    def test_update_history_rejects_unverified_iperf3_metrics(self) -> None:
        metrics = [
            {
                "name": "virtio-net-iperf3/forward/throughput",
                "unit": "Gbps",
                "value": 0.495,
            }
        ]
        for history, source in (([], None), ({"axvisor": []}, "axvisor")):
            with self.subTest(source=source):
                with self.assertRaisesRegex(
                    ValueError, "unverified iperf3 metric"
                ):
                    ci_perf_dashboard.update_history(
                        history,
                        "2026-09-20",
                        "rev",
                        metrics,
                        source,
                        "123456",
                    )

    def test_update_history_records_verified_iperf3_metric(self) -> None:
        metrics = [
            {
                "name": "virtio-net-iperf3/forward/throughput",
                "unit": "Gbps",
                "value": 0.495,
                "verified": True,
            }
        ]
        starry_entry = {
            "date": "2026-09-19",
            "revision": "starry-rev",
            "metrics": [],
        }

        history = ci_perf_dashboard.update_history(
            {"starry": [starry_entry]},
            "2026-09-20",
            "ax-rev",
            metrics,
            "axvisor",
            "123456",
        )

        self.assertEqual(
            history,
            {
                "starry": [starry_entry],
                "axvisor": [
                    {
                        "date": "2026-09-20",
                        "revision": "ax-rev",
                        "run_id": "123456",
                        "metrics": metrics,
                    }
                ],
            },
        )


if __name__ == "__main__":
    unittest.main()
