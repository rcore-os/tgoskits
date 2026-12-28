#!/usr/bin/env python3

import importlib.util
import io
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

MODULE_PATH = Path(__file__).with_name("ci_perf_report.py")
SPEC = importlib.util.spec_from_file_location("ci_perf_report", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_perf_report = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_perf_report)


class PerformanceReportTests(unittest.TestCase):
    def test_runtime_memory_requires_one_complete_formal_result(self):
        check = "arceos-performance-runtime-memory-aarch64"
        result = (
            "ARCEOS_RUNTIME_MEMORY_RESULT linux_pss_mib=200.125 "
            "arceos_pss_mib=50.03125 reduction_percent=75.0"
        )
        log = f"[宿主] 稳态 PSS 采样\n{result}\n"
        self.assertEqual(
            ci_perf_report.render_benchmarks(log),
            [
                {"name": "runtime-memory/pss/linux", "unit": "MiB", "value": 200.125},
                {"name": "runtime-memory/pss/arceos", "unit": "MiB", "value": 50.03125},
                {"name": "runtime-memory/reduction", "unit": "%", "value": 75.0},
            ],
        )
        report = ci_perf_report.render_report(check, "Runtime memory", log)
        self.assertIn("#### ArceOS benchmark metrics", report)
        self.assertIn("| runtime-memory/reduction | % | 75.0 |", report)
        for invalid in (
            "smoke-ok",
            log + result,
            result.replace("linux_pss_mib", "linux_pss_kib"),
            result.replace("50.03125", "NaN"),
            result.replace("75.0", "1e999"),
            result + " reduction_percent=70",
            log + "[VM 1] VCPU_PERF_RESULT blocks_per_second=1\n",
        ):
            with self.subTest(log=invalid), self.assertRaises(ValueError):
                ci_perf_report.render_report(check, "Runtime memory", invalid)

    def test_performance_report_renders_supported_axvisor_results(self):
        log_text = "\n".join(
            [
                "[VM 1] VCPU_PERF_SAMPLE index=0 blocks=1099483 "
                "elapsed_ns=3000001123 timer_wakes=3011 checksum=841832",
                "[VM 1] VCPU_PERF_SAMPLE index=1 blocks=1100123 "
                "elapsed_ns=3000000987 timer_wakes=3010 checksum=841890",
                "[VM 1] VCPU_PERF_RESULT blocks_per_second=365334.20 "
                "baseline=364822.00 threshold=328339.80 samples=[364474.50,365334.20]",
                "[VM 1] VCPU_PERF_PASS",
            ]
        )
        report = ci_perf_report.render_report(
            "board",
            "Board OrangePi 5 Plus · Single ArceOS guest performance",
            log_text,
        )

        self.assertIn("#### vCPU samples (per window)", report)
        self.assertIn(
            "| index | blocks | elapsed_ns | timer_wakes | checksum |", report
        )
        self.assertIn("| 1 | 1100123 | 3000000987 | 3010 | 841890 |", report)
        self.assertIn("#### vCPU throughput result", report)
        self.assertIn(
            "| blocks_per_second | baseline | threshold | samples |", report
        )
        self.assertIn(
            "| 365334.20 | 364822.00 | 328339.80 | [364474.50,365334.20] |", report
        )
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {
                    "name": "vcpu-perf/blocks_per_second",
                    "unit": "blocks/s",
                    "value": 365334.20,
                }
            ],
        )

    def test_performance_report_renders_ivshmem_benchmark_result(self):
        log_text = "\n".join(
            [
                "[test_output] ========================================",
                "[test_output] average sendBandwidth = 2263.10 MB/s, "
                "average receiveBandwidth = 1505.03 MB/s, "
                "testTime = 100, datasize = 262144",
                "[test_output] average sendBandwidth = 2287.42 MB/s, "
                "average receiveBandwidth = 2045.21 MB/s, "
                "testTime = 100, datasize = 1048576",
                "AXVISOR_IVSHMEM_BENCH_RESULT=PASS cases=4 testTime=100 "
                "bytes=1232076800 chunks=400",
            ]
        )
        report = ci_perf_report.render_report(
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-benchmark",
            "Board OrangePi 5 Plus · IVSHMEM Zephyr-Linux benchmark",
            log_text,
        )

        self.assertIn("#### IVSHMEM benchmark per-case bandwidth", report)
        self.assertIn(
            "| datasize | sendBandwidth (MB/s) | receiveBandwidth (MB/s) | testTime |",
            report,
        )
        self.assertIn("| 262144 (256 KiB) | 2263.10 | 1505.03 | 100 |", report)
        self.assertIn("| 1048576 (1 MiB) | 2287.42 | 2045.21 | 100 |", report)
        self.assertIn("#### IVSHMEM benchmark result", report)
        self.assertIn("| status | cases | testTime | bytes | chunks |", report)
        self.assertIn("| PASS | 4 | 100 | 1232076800 | 400 |", report)
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {"name": "ivshmem-bench/send/256KiB", "unit": "MB/s", "value": 2263.10},
                {"name": "ivshmem-bench/receive/256KiB", "unit": "MB/s", "value": 1505.03},
                {"name": "ivshmem-bench/send/1MiB", "unit": "MB/s", "value": 2287.42},
                {"name": "ivshmem-bench/receive/1MiB", "unit": "MB/s", "value": 2045.21},
            ],
        )

    def test_ivshmem_roundtrip_metrics_keep_their_own_series(self):
        row = (
            "[VM 1] [test_output] average sendBandwidth = 1000.23 MB/s, "
            "average receiveBandwidth = 1500.34 MB/s, "
            "testTime = 100, datasize = 262144"
        )
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_IVSHMEM_BENCH_MODE=roundtrip",
                row,
                "AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=roundtrip cases=4 testTime=100 "
                "sent_bytes=1232076800 received_bytes=1232076800 verified_chunks=400",
                row,
            ]
        )
        report = ci_perf_report.render_report("board", "IVSHMEM", log_text)
        self.assertIn("| datasize | Linux send (MiB/s) | Linux receive (MiB/s) | testTime |", report)
        self.assertIn("| PASS | roundtrip | 4 | 100 | 1232076800 | 1232076800 | 400 |", report)
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {"name": "ivshmem-roundtrip/linux-send/256KiB", "unit": "MiB/s", "value": 1000.23},
                {"name": "ivshmem-roundtrip/linux-receive/256KiB", "unit": "MiB/s", "value": 1500.34},
                {"name": "ivshmem-bench/send/256KiB", "unit": "MB/s", "value": 1000.23},
                {"name": "ivshmem-bench/receive/256KiB", "unit": "MB/s", "value": 1500.34},
            ],
        )

    def test_performance_report_renders_starry_result_lines(self):
        log_text = "\n".join(
            [
                "BLOCK_BENCH_RESULT op=read round=5 mib_s=123.4",
                "LTP_NETSTRESS_RESULT case=tcp-rr median_ms=2",
                'WAKEUP_LATENCY_RESULT {"case":"foo","policy":"other","p50_ns":9}',
                "STARRY_NETWORK_BENCH_RESULT case=T01 direction=tx median_mbps=100.5",
                "[test_output] STARRY_NETWORK_BENCH_RESULT case=T03 direction=rx median_mbps=90.25",
                "uvc-fps: done avg_fps=30 avg_throughput_mib_s=4.5",
            ]
        )
        report = ci_perf_report.render_report(
            "starry-performance",
            "Starry performance",
            log_text,
        )
        self.assertIn("#### Starry benchmark metrics", report)
        self.assertIn("| block-io/read | MiB/s | 123.4 |", report)
        metrics = ci_perf_report.render_benchmarks(log_text)
        self.assertEqual(
            metrics,
            [
                {"name": "block-io/read", "unit": "MiB/s", "value": 123.4},
                {"name": "netstress/tcp-rr", "unit": "ms", "value": 2.0},
                {"name": "wakeup/foo/other/p50", "unit": "ns", "value": 9.0},
                {"name": "network-throughput/T01/tx", "unit": "Mbps", "value": 100.5},
                {"name": "network-throughput/T03/rx", "unit": "Mbps", "value": 90.25},
                {"name": "uvc/avg_fps", "unit": "frames/s", "value": 30.0},
                {"name": "uvc/avg_throughput_mib_s", "unit": "MiB/s", "value": 4.5},
            ],
        )

        # Partial numbers and lookalike fields must not satisfy a required family.
        for family, malformed in (
            ("netstress", "LTP_NETSTRESS_RESULT case=tcp-rr median_ms=2oops"),
            ("sysbench", "NOT_METRIC cpu events_per_second 4.0"),
            ("block-io", "BLOCK_BENCH_RESULT op=read read_mib_s=123.4"),
            ("compile-sim", "COMPILE_SIM_RESULT jobs=4 median_us=12.3"),
            ("wakeup", 'WAKEUP_LATENCY_RESULT {"case":"foo","p50_ns":true}'),
        ):
            with self.subTest(family=family):
                self.assertEqual(ci_perf_report.render_benchmarks(malformed), [])
                with self.assertRaisesRegex(ValueError, "missing Starry benchmark metrics"):
                    ci_perf_report.render_report("starry-performance", "Starry", malformed, family)

    def test_block_rw_non_default_profile_is_part_of_metric_names(self):
        log_text = "\n".join(
            [
                "block-rw-bench: io_model=buffered-file write_scope=write-syscalls "
                "fsync=false request_bytes=512 max_transfer_bytes=512 "
                "boundary_coverage=partial drop_caches=false "
                "boundary=full-file-stack-not-raw-request-latency",
                "block-rw-bench: case=sector write_mib_s=12.5 read_mib_s=8.5 elapsed_ms=100",
            ]
        )

        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {
                    "name": "block-rw/sector/fsync-false-boundary-partial-request-512-max-transfer-512/write_mib_s",
                    "unit": "MiB/s",
                    "value": 12.5,
                },
                {
                    "name": "block-rw/sector/fsync-false-boundary-partial-request-512-max-transfer-512/read_mib_s",
                    "unit": "MiB/s",
                    "value": 8.5,
                },
                {
                    "name": "block-rw/sector/fsync-false-boundary-partial-request-512-max-transfer-512/elapsed",
                    "unit": "ms",
                    "value": 100.0,
                },
            ],
        )

    def test_performance_report_renders_task_switch_groups(self):
        lines = ["AXVISOR_TASK_SWITCH_BENCH_BEGIN groups=10"]
        for index in range(10):
            prefix = "[VM 1] " if index % 2 else ""
            lines.append(
                f"{prefix}AXVISOR_TASK_SWITCH_GROUP_SUMMARY index={index} "
                f"samples_per_direction=1000000 avg_cycles={1700 + index} "
                "min_cycles=1632 max_cycles=15879"
            )
        lines.append("AXVISOR_TASK_SWITCH_BENCH_DONE")
        report = ci_perf_report.render_report("task-switch", "Task switch", "\n".join(lines))
        self.assertIn("#### Task switch cycles (per group)", report)
        self.assertIn(
            "| index | samples_per_direction | avg_cycles | min_cycles | max_cycles |",
            report,
        )
        for index in range(10):
            self.assertIn(
                f"| {index} | 1000000 | {1700 + index} | 1632 | 15879 |", report
            )
        self.assertEqual(
            ci_perf_report.render_benchmarks("\n".join(lines)),
            [
                {
                    "name": f"task-switch/avg_cycles/index-{index}",
                    "unit": "cycles",
                    "value": float(1700 + index),
                }
                for index in range(10)
            ],
        )
        with self.assertRaises(ValueError):
            ci_perf_report.render_report(
                "task-switch", "Task switch", "AXVISOR_TASK_SWITCH_BENCH_BEGIN groups=10"
            )

    def test_historical_ivshmem_latency_without_notify_remains_unpublished(self):
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_IVSHMEM_LATENCY_MODE=roundtrip frame_bytes=48 "
                "warmup=200 iterations=1000",
                "[VM 1] [test_output] latency roundtrip frame_bytes=48 "
                "iterations=1000 warmup=200 min_ns=21400 avg_ns=25150 "
                "p50_ns=24800 p95_ns=30200 p99_ns=35100 max_ns=41200",
                "AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=latency iterations=1000 "
                "frame_bytes=48 roundtrips=1000 verified=1000",
            ]
        )
        report = ci_perf_report.render_report(
            "board",
            "IVSHMEM latency",
            log_text,
        )

        *_, parsed_latency = ci_perf_report.parse_log(log_text)
        self.assertEqual([row["notify"] for row in parsed_latency], ["unknown"])
        self.assertIn("#### IVSHMEM latency metrics (ns)", report)
        self.assertIn(
            "| frame_bytes | iterations | warmup | min_ns | avg_ns | p50_ns | "
            "p95_ns | p99_ns | max_ns | notify | publish_status |",
            report,
        )
        self.assertIn(
            "| 48 | 1000 | 200 | 21400 | 25150 | 24800 | 30200 | 35100 | "
            "41200 | unknown | not published: notify must be poll |",
            report,
        )
        self.assertIn("#### IVSHMEM benchmark result", report)
        self.assertIn("| PASS | latency | 48 | 1000 | 1000 | 1000 |", report)
        self.assertEqual(ci_perf_report.render_benchmarks(log_text), [])
        # A latency run never feeds the bandwidth tables or series.
        self.assertNotIn("#### IVSHMEM roundtrip per-case bandwidth", report)
        self.assertNotIn("#### IVSHMEM benchmark per-case bandwidth", report)

    def test_ivshmem_latency_rejects_inconsistent_samples(self):
        good = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200 notify=poll"
        )
        unordered = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=32000 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200"
        )
        wrong_frame = (
            "[test_output] latency roundtrip frame_bytes=64 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200"
        )
        zero_values = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=0 "
            "warmup=200 min_ns=21400 avg_ns=0 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200"
        )
        avg_out_of_range = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=100 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200"
        )
        zero_min = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=0 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200"
        )
        log_text = "\n".join(
            [good, unordered, wrong_frame, zero_values, avg_out_of_range, zero_min]
        )
        report = ci_perf_report.render_report("board", "IVSHMEM latency", log_text)

        self.assertIn(
            "| 48 | 1000 | 200 | 21400 | 25150 | 24800 | 30200 | 35100 | "
            "41200 | poll | published |",
            report,
        )
        self.assertNotIn("| 64 |", report)
        self.assertNotIn("| 0 | 1000 |", report)
        self.assertIn("> 已忽略 5 条不一致的 IVSHMEM 延迟样本", report)
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {"name": "ivshmem-latency/roundtrip/min", "unit": "us", "value": 21.4},
                {"name": "ivshmem-latency/roundtrip/avg", "unit": "us", "value": 25.15},
                {"name": "ivshmem-latency/roundtrip/p50", "unit": "us", "value": 24.8},
                {"name": "ivshmem-latency/roundtrip/p95", "unit": "us", "value": 30.2},
                {"name": "ivshmem-latency/roundtrip/p99", "unit": "us", "value": 35.1},
                {"name": "ivshmem-latency/roundtrip/max", "unit": "us", "value": 41.2},
            ],
        )

    def test_ivshmem_latency_rejects_trailing_suffix_after_max_ns(self):
        junk = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=343292oops"
        )
        self.assertIsNone(ci_perf_report.IVSHMEM_LATENCY_PATTERN.search(junk))
        self.assertEqual(ci_perf_report.render_benchmarks(junk), [])
        with self.assertRaises(ValueError):
            ci_perf_report.render_report("board", "IVSHMEM latency", junk)

    def test_performance_report_renders_polling_latency_result(self):
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_IVSHMEM_LATENCY_MODE=roundtrip frame_bytes=48 "
                "warmup=200 iterations=1000 notify=poll",
                "[VM 1] [test_output] latency roundtrip frame_bytes=48 "
                "iterations=1000 warmup=200 min_ns=3100 avg_ns=4200 "
                "p50_ns=4100 p95_ns=5600 p99_ns=6900 max_ns=8200 notify=poll",
                "AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=latency iterations=1000 "
                "frame_bytes=48 roundtrips=1000 verified=1000",
            ]
        )
        report = ci_perf_report.render_report(
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-latency",
            "Board OrangePi 5 Plus · IVSHMEM Linux-Zephyr roundtrip latency",
            log_text,
        )

        self.assertIn(
            "| frame_bytes | iterations | warmup | min_ns | avg_ns | p50_ns | "
            "p95_ns | p99_ns | max_ns | notify | publish_status |",
            report,
        )
        self.assertIn(
            "| 48 | 1000 | 200 | 3100 | 4200 | 4100 | 5600 | 6900 | 8200 | "
            "poll | published |",
            report,
        )
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {"name": "ivshmem-latency/roundtrip/min", "unit": "us", "value": 3.1},
                {"name": "ivshmem-latency/roundtrip/avg", "unit": "us", "value": 4.2},
                {"name": "ivshmem-latency/roundtrip/p50", "unit": "us", "value": 4.1},
                {"name": "ivshmem-latency/roundtrip/p95", "unit": "us", "value": 5.6},
                {"name": "ivshmem-latency/roundtrip/p99", "unit": "us", "value": 6.9},
                {"name": "ivshmem-latency/roundtrip/max", "unit": "us", "value": 8.2},
            ],
        )

    def test_ivshmem_latency_keeps_unpublished_modes_and_rejects_invalid_notify(self):
        doorbell = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200 notify=doorbell"
        )
        invalid = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200 notify=sleep"
        )
        # A line from before the notify token existed stays in the details as
        # unknown, but is never published as poll.
        legacy = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=51400 avg_ns=60150 p50_ns=59800 p95_ns=67200 "
            "p99_ns=70100 max_ns=71200"
        )
        log_text = "\n".join([doorbell, invalid, legacy])
        *_, parsed_latency = ci_perf_report.parse_log(log_text)
        self.assertEqual(
            [row["notify"] for row in parsed_latency],
            ["doorbell", "sleep", "unknown"],
        )
        report = ci_perf_report.render_report("board", "IVSHMEM latency", log_text)

        self.assertIn("| doorbell | not published: notify must be poll |", report)
        self.assertIn("| unknown | not published: notify must be poll |", report)
        self.assertNotIn("| sleep |", report)
        self.assertIn("> 已忽略 1 条不一致的 IVSHMEM 延迟样本", report)
        self.assertEqual(ci_perf_report.render_benchmarks(log_text), [])

    def test_ivshmem_latency_publishes_only_poll_and_preserves_bandwidth(self):
        bandwidth_256 = (
            "[test_output] average sendBandwidth = 2263.10 MB/s, "
            "average receiveBandwidth = 1505.03 MB/s, "
            "testTime = 100, datasize = 262144"
        )
        bandwidth_1m = (
            "[test_output] average sendBandwidth = 1000.00 MB/s, "
            "average receiveBandwidth = 900.00 MB/s, "
            "testTime = 100, datasize = 1048576"
        )
        poll = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        doorbell = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=4.208 avg_us=4.621 p50_us=4.500 p95_us=4.500 "
            "p99_us=4.792 max_us=60.958 notify=doorbell"
        )
        unknown = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=5.208 avg_us=5.621 p50_us=5.500 p95_us=5.500 "
            "p99_us=5.792 max_us=60.958"
        )
        log_text = "\n".join([bandwidth_256, bandwidth_1m, poll, doorbell, unknown])

        *_, parsed_latency = ci_perf_report.parse_log(log_text)
        self.assertEqual(
            [row["notify"] for row in parsed_latency],
            ["poll", "doorbell", "unknown"],
        )

        poll_metrics = [
            {"name": "ivshmem-latency/roundtrip/min", "unit": "us", "value": 3.208},
            {"name": "ivshmem-latency/roundtrip/avg", "unit": "us", "value": 3.621},
            {"name": "ivshmem-latency/roundtrip/p50", "unit": "us", "value": 3.5},
            {"name": "ivshmem-latency/roundtrip/p95", "unit": "us", "value": 3.5},
            {"name": "ivshmem-latency/roundtrip/p99", "unit": "us", "value": 3.792},
            {"name": "ivshmem-latency/roundtrip/max", "unit": "us", "value": 60.958},
        ]
        bandwidth_metrics = [
            {"name": "ivshmem-bench/send/256KiB", "unit": "MB/s", "value": 2263.10},
            {"name": "ivshmem-bench/receive/256KiB", "unit": "MB/s", "value": 1505.03},
            {"name": "ivshmem-bench/send/1MiB", "unit": "MB/s", "value": 1000.0},
            {"name": "ivshmem-bench/receive/1MiB", "unit": "MB/s", "value": 900.0},
        ]
        published = ci_perf_report.render_benchmarks(log_text)
        self.assertEqual(len(published), 10)
        self.assertEqual(published, [*bandwidth_metrics, *poll_metrics])
        self.assertEqual(ci_perf_report.render_benchmarks(poll), poll_metrics)
        self.assertEqual(ci_perf_report.render_benchmarks(doorbell), [])
        self.assertEqual(ci_perf_report.render_benchmarks(unknown), [])

        report = ci_perf_report.render_report("board", "IVSHMEM latency", log_text)
        self.assertIn("#### IVSHMEM benchmark per-case bandwidth", report)
        self.assertIn(
            "| 48 | 1000 | 200 | 3.208 | 3.621 | 3.500 | 3.500 | 3.792 | "
            "60.958 | poll | published |",
            report,
        )
        self.assertIn(
            "| 48 | 1000 | 200 | 4.208 | 4.621 | 4.500 | 4.500 | 4.792 | "
            "60.958 | doorbell | not published: notify must be poll |",
            report,
        )
        self.assertIn(
            "| 48 | 1000 | 200 | 5.208 | 5.621 | 5.500 | 5.500 | 5.792 | "
            "60.958 | unknown | not published: notify must be poll |",
            report,
        )

    def test_formal_ivshmem_publish_requires_poll_while_report_keeps_details(self):
        bandwidth = (
            "[test_output] average sendBandwidth = 2263.10 MB/s, "
            "average receiveBandwidth = 1505.03 MB/s, "
            "testTime = 100, datasize = 262144"
        )
        poll = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        doorbell = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=4.208 avg_us=4.621 p50_us=4.500 p95_us=4.500 "
            "p99_us=4.792 max_us=60.958 notify=doorbell"
        )
        unknown = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=5.208 avg_us=5.621 p50_us=5.500 p95_us=5.500 "
            "p99_us=5.792 max_us=60.958"
        )
        invalid_poll = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=4.000 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        formal_ids = (
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem",
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-latency",
        )
        missing_poll_logs = (
            (doorbell, "| doorbell | not published: notify must be poll |"),
            (unknown, "| unknown | not published: notify must be poll |"),
            (bandwidth, "#### IVSHMEM benchmark per-case bandwidth"),
            (
                "\n".join([bandwidth, doorbell, unknown]),
                "| unknown | not published: notify must be poll |",
            ),
            (
                "\n".join([bandwidth, invalid_poll]),
                "> 已忽略 1 条不一致的 IVSHMEM 延迟样本",
            ),
        )
        for check_id in formal_ids:
            for log_text, expected_detail in missing_poll_logs:
                with self.subTest(check_id=check_id, log=log_text):
                    with self.assertRaisesRegex(
                        ValueError, "missing valid poll IVSHMEM latency result"
                    ):
                        ci_perf_report.render_benchmarks(log_text, check_id)
                    report = ci_perf_report.render_report(check_id, "IVSHMEM", log_text)
                    self.assertIn(expected_detail, report)

            mixed = "\n".join([bandwidth, poll, doorbell, unknown])
            metrics = ci_perf_report.render_benchmarks(mixed, check_id)
            self.assertEqual(len(metrics), 8)
            self.assertEqual(
                metrics[2:],
                [
                    {"name": "ivshmem-latency/roundtrip/min", "unit": "us", "value": 3.208},
                    {"name": "ivshmem-latency/roundtrip/avg", "unit": "us", "value": 3.621},
                    {"name": "ivshmem-latency/roundtrip/p50", "unit": "us", "value": 3.5},
                    {"name": "ivshmem-latency/roundtrip/p95", "unit": "us", "value": 3.5},
                    {"name": "ivshmem-latency/roundtrip/p99", "unit": "us", "value": 3.792},
                    {"name": "ivshmem-latency/roundtrip/max", "unit": "us", "value": 60.958},
                ],
            )
            report = ci_perf_report.render_report(check_id, "IVSHMEM", mixed)
            self.assertIn("| poll | published |", report)
            self.assertIn("| doorbell | not published: notify must be poll |", report)
            self.assertIn("| unknown | not published: notify must be poll |", report)

    def test_cli_keeps_formal_detail_before_publish_failure(self):
        doorbell = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=4.208 avg_us=4.621 p50_us=4.500 p95_us=4.500 "
            "p99_us=4.792 max_us=60.958 notify=doorbell"
        )
        unknown = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=5.208 avg_us=5.621 p50_us=5.500 p95_us=5.500 "
            "p99_us=5.792 max_us=60.958"
        )
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log.txt"
            report = Path(directory) / "report.md"
            output = Path(directory) / "metrics.json"
            log.write_text("\n".join([doorbell, unknown]), encoding="utf-8")
            args = [
                "ci_perf_report.py",
                "--check-id",
                "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem",
                "--check-name",
                "IVSHMEM",
                "--log",
                str(log),
                "--output",
                str(report),
                "--json-output",
                str(output),
            ]
            stderr = io.StringIO()
            with patch.object(sys, "argv", args), redirect_stderr(stderr):
                self.assertEqual(ci_perf_report.main(), 1)

            report_text = report.read_text(encoding="utf-8")
            self.assertIn("| doorbell | not published: notify must be poll |", report_text)
            self.assertIn("| unknown | not published: notify must be poll |", report_text)
            self.assertFalse(output.exists())
            self.assertIn(
                "missing valid poll IVSHMEM latency result", stderr.getvalue()
            )

            first = doorbell.replace("doorbell", "poll")
            second = unknown + " notify=poll"
            log.write_text("\n".join([first, second]), encoding="utf-8")
            stderr = io.StringIO()
            with patch.object(sys, "argv", args), redirect_stderr(stderr):
                self.assertEqual(ci_perf_report.main(), 1)
            self.assertRegex(stderr.getvalue(), "conflicting.*poll")
            self.assertFalse(output.exists())
            detail = report.read_text(encoding="utf-8")
            self.assertIn("4.208", detail)
            self.assertIn("5.208", detail)
            self.assertEqual(detail.count("| poll | not published: conflicting"), 2)

    def test_performance_report_renders_microsecond_latency_result(self):
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_IVSHMEM_LATENCY_MODE=roundtrip frame_bytes=48 "
                "warmup=200 iterations=1000 notify=poll",
                "[VM 1] [test_output] latency roundtrip frame_bytes=48 "
                "iterations=1000 warmup=200 min_us=3.208 avg_us=3.621 "
                "p50_us=3.500 p95_us=3.500 p99_us=3.792 max_us=60.958 notify=poll",
                "AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=latency iterations=1000 "
                "frame_bytes=48 roundtrips=1000 verified=1000",
            ]
        )
        report = ci_perf_report.render_report(
            "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-latency",
            "Board OrangePi 5 Plus · IVSHMEM Linux-Zephyr roundtrip latency",
            log_text,
        )

        self.assertIn("#### IVSHMEM latency metrics (us)", report)
        self.assertNotIn("#### IVSHMEM latency metrics (ns)", report)
        self.assertIn(
            "| frame_bytes | iterations | warmup | min_us | avg_us | p50_us | "
            "p95_us | p99_us | max_us | notify | publish_status |",
            report,
        )
        self.assertIn(
            "| 48 | 1000 | 200 | 3.208 | 3.621 | 3.500 | 3.500 | 3.792 | "
            "60.958 | poll | published |",
            report,
        )
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {"name": "ivshmem-latency/roundtrip/min", "unit": "us", "value": 3.208},
                {"name": "ivshmem-latency/roundtrip/avg", "unit": "us", "value": 3.621},
                {"name": "ivshmem-latency/roundtrip/p50", "unit": "us", "value": 3.5},
                {"name": "ivshmem-latency/roundtrip/p95", "unit": "us", "value": 3.5},
                {"name": "ivshmem-latency/roundtrip/p99", "unit": "us", "value": 3.792},
                {"name": "ivshmem-latency/roundtrip/max", "unit": "us", "value": 60.958},
            ],
        )

    def test_ivshmem_latency_publishes_equivalent_poll_rows_once(self):
        microsecond = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        nanosecond = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=3208 avg_ns=3621 p50_ns=3500 p95_ns=3500 "
            "p99_ns=3792 max_ns=60958 notify=poll"
        )
        bandwidth = (
            "AXVISOR_IVSHMEM_BENCH_MODE=roundtrip\n"
            "[test_output] average sendBandwidth = 1000.00 MB/s, "
            "average receiveBandwidth = 900.00 MB/s, testTime = 100, datasize = 1048576"
        )
        check = "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem"
        for first, second in (
            (microsecond, microsecond), (nanosecond, nanosecond),
            (microsecond, nanosecond), (nanosecond, microsecond),
        ):
            with self.subTest(first=first, second=second):
                text = "\n".join([first, second])
                metrics = ci_perf_report.render_benchmarks(text, check)
                self.assertEqual(len(metrics), 6)
                self.assertEqual({m["unit"] for m in metrics}, {"us"})
                self.assertEqual(
                    [m["value"] for m in metrics], [3.208, 3.621, 3.5, 3.5, 3.792, 60.958]
                )

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "log.txt"
            report = root / "report.md"
            output = root / "reports" / f"{check}.json"
            log.write_text(
                "\n".join([bandwidth, nanosecond, microsecond, microsecond]), encoding="utf-8"
            )
            args = [
                "ci_perf_report.py", "--check-id", check, "--check-name", "IVSHMEM",
                "--log", str(log), "--output", str(report), "--json-output", str(output),
            ]
            with patch.object(sys, "argv", args):
                self.assertEqual(ci_perf_report.main(), 0)
            # Use the bridge's real duplicate-name check on the generated artifact.
            result = subprocess.run(
                [
                    sys.executable, str(MODULE_PATH.with_name("ci_perf_updates.py")),
                    "--source", f"axvisor={output.parent}", "--output-dir", str(root),
                    "--output-file", str(root / "outputs"),
                ],
                capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            metrics = json.loads((root / "axvisor.json").read_text(encoding="utf-8"))
            self.assertEqual(metrics[:2], [
                {"name": "ivshmem-roundtrip/linux-send/1MiB", "unit": "MiB/s", "value": 1000.0},
                {"name": "ivshmem-roundtrip/linux-receive/1MiB", "unit": "MiB/s", "value": 900.0},
            ])
            self.assertEqual(metrics[2:], ci_perf_report.render_benchmarks(microsecond, check))
            detail = report.read_text(encoding="utf-8")
            self.assertIn("#### IVSHMEM latency metrics (us)", detail)
            self.assertIn("#### IVSHMEM latency metrics (ns)", detail)
            self.assertIn("60958 | poll | published |", detail)
            self.assertEqual(detail.count("60.958 | poll | not published: duplicate"), 2)

    def test_ivshmem_latency_rejects_conflicting_poll_samples(self):
        check = "test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem"
        poll = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        other = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_ns=21400 avg_ns=25150 p50_ns=24800 p95_ns=30200 "
            "p99_ns=35100 max_ns=41200 notify=poll"
        )
        for conflict in (
            other,
            poll.replace("3.621", "3.622"),
            poll.replace("warmup=200", "warmup=100"),
            poll.replace("iterations=1000", "iterations=999"),
        ):
            with self.subTest(conflict=conflict):
                text = "\n".join([poll, conflict, poll])
                with self.assertRaisesRegex(ValueError, "conflicting.*poll"):
                    ci_perf_report.render_benchmarks(text, check)
                detail = ci_perf_report.render_report(check, "IVSHMEM", text)
                self.assertEqual(detail.count("| poll | not published: conflicting"), 3)
                self.assertNotIn("| poll | published |", detail)

    def test_ivshmem_latency_rejects_lines_that_do_not_carry_one_unit(self):
        mixed_units = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_ns=3621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        two_decimals = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.20 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        four_decimals = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.9580 notify=poll"
        )
        missing_max = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 notify=poll"
        )
        for line in (mixed_units, two_decimals, four_decimals, missing_max):
            self.assertIsNone(ci_perf_report.IVSHMEM_LATENCY_PATTERN.search(line), line)
            self.assertEqual(ci_perf_report.render_benchmarks(line), [], line)
        # A row built outside the pattern still cannot pick one scale for a
        # mixture of the two field sets.
        mixed_row = {
            "frame_bytes": "48",
            "iterations": "1000",
            "warmup": "200",
            "min_us": "3.208",
            "avg_us": "3.621",
            "p50_us": "3.500",
            "p95_us": "3.500",
            "p99_us": "3.792",
            "max_ns": "60958",
            "notify": "poll",
        }
        self.assertIsNone(ci_perf_report.ivshmem_latency_row_unit(mixed_row))
        self.assertIsNone(ci_perf_report.ivshmem_latency_sample(mixed_row))

    def test_ivshmem_latency_rejects_impossible_microsecond_samples(self):
        good = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        # The ordering checks run on the integer nanoseconds the microsecond
        # form restores, so a sample whose percentiles cross is still invalid.
        zero_min = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=0.000 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        unordered = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=4.000 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        avg_out_of_range = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=0.100 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        zero_avg = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=0.000 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958 notify=poll"
        )
        log_text = "\n".join([good, zero_min, unordered, avg_out_of_range, zero_avg])
        report = ci_perf_report.render_report("board", "IVSHMEM latency", log_text)

        self.assertIn("#### IVSHMEM latency metrics (us)", report)
        self.assertIn(
            "| 48 | 1000 | 200 | 3.208 | 3.621 | 3.500 | 3.500 | 3.792 | "
            "60.958 | poll | published |",
            report,
        )
        self.assertNotIn("| 0.000 |", report)
        self.assertNotIn("| 4.000 |", report)
        self.assertIn("> 已忽略 4 条不一致的 IVSHMEM 延迟样本", report)
        self.assertEqual(len(ci_perf_report.render_benchmarks(log_text)), 6)

    def test_ivshmem_latency_rejects_trailing_suffix_after_max_us(self):
        junk = (
            "[test_output] latency roundtrip frame_bytes=48 iterations=1000 "
            "warmup=200 min_us=3.208 avg_us=3.621 p50_us=3.500 p95_us=3.500 "
            "p99_us=3.792 max_us=60.958oops notify=poll"
        )
        self.assertIsNone(ci_perf_report.IVSHMEM_LATENCY_PATTERN.search(junk))
        self.assertEqual(ci_perf_report.render_benchmarks(junk), [])
        with self.assertRaises(ValueError):
            ci_perf_report.render_report("board", "IVSHMEM latency", junk)


class AxvisorFormalKtestReportTests(unittest.TestCase):
    vcpu_id = "test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf"
    vcpu_name = "Board OrangePi 5 Plus · Single ArceOS guest performance"
    vcpu_module = "vcpu_perf::tests"
    vcpu_case = "guest_throughput_under_host_contention"
    task_id = "test-axvisor-self-hosted-board-orangepi-5-plus-task-switch"
    task_name = "Board OrangePi 5 Plus · Task switch"
    task_module = "task_switch::tests"
    task_case = "fifo_guest_task_switch_measurement"

    def axtest_pass_lines(self, module, name):
        return [
            f"ok 1 {module}::{name}",
            f"AXTEST_CASE status=pass module={module} name={name}",
            "AXTEST_SUMMARY pass=1 fail=0 skip=0 total=1",
            "AXTEST_SUITE_OK",
        ]

    def vcpu_guest_lines(self):
        lines = ["VCPU_PERF_LOAD_READY cpu=0"]
        for index in range(6):
            prefix = "[VM 1] " if index % 2 else ""
            lines.append(
                f"{prefix}VCPU_PERF_SAMPLE index={index} "
                f"blocks={1000000 + index * 1000} "
                f"elapsed_ns={3000000000 + index} timer_wakes={3000 + index} "
                f"checksum={1 + index}"
            )
        lines.extend([
            "[VM 1] VCPU_PERF_DONE windows=5",
            "VCPU_PERF_RESULT blocks_per_second=535208.14 baseline=364822.00 "
            "threshold=328339.80 "
            "samples=[464474.50, 474474.50, 535208.14, 550000.00, 560000.00]",
            "VCPU_PERF_PASS",
        ])
        return lines

    def vcpu_log(self):
        return "\n".join([
            *self.vcpu_guest_lines(),
            *self.axtest_pass_lines(self.vcpu_module, self.vcpu_case),
        ])

    def task_guest_lines(self, *, pmu=True):
        lines = []
        if pmu:
            lines.append("TASK_SWITCH_PROFILE=pmu")
        for index in range(30):
            prefix = "[VM 1] " if index % 2 else ""
            lines.append(
                f"{prefix}AXVISOR_TASK_SWITCH_GROUP_SUMMARY index={index} "
                "samples_per_direction=5000000 "
                f"avg_cycles={650 + index % 10} min_cycles=617 "
                f"max_cycles={4700 + index % 10}"
            )
        lines.extend([
            "TASK_SWITCH_SUMMARY rounds=30 samples_per_round=10000000 "
            "avg_ns=847 avg_cycles=656",
            "[VM 1] Bencher end",
        ])
        return lines

    def task_log(self, *, pmu=True):
        return "\n".join([
            *self.task_guest_lines(pmu=pmu),
            *self.axtest_pass_lines(self.task_module, self.task_case),
        ])

    def assert_formal_rejected(self, check_id, log_text):
        with self.assertRaises(ValueError):
            ci_perf_report.render_report(check_id, "Formal AxVisor", log_text)
        with self.assertRaises(ValueError):
            ci_perf_report.render_benchmarks(log_text, check_id)

    def assert_cases_rejected(self, check_id, cases):
        for name, log_text in cases.items():
            with self.subTest(name=name):
                self.assert_formal_rejected(check_id, log_text)

    def move_host_before(self, log_text, marker):
        lines = log_text.splitlines()
        host = [line for line in lines if line.startswith(("ok 1 ", "AXTEST_"))]
        body = [line for line in lines if line not in host]
        position = next(i for i, line in enumerate(body) if marker in line)
        return "\n".join([*body[:position], *host, *body[position:]])

    def test_formal_ktest_contract_accepts_complete_host_success(self):
        vcpu_log = self.vcpu_log()
        vcpu_report = ci_perf_report.render_report(self.vcpu_id, self.vcpu_name, vcpu_log)
        self.assertIn(
            "| 535208.14 | 364822.00 | 328339.80 | "
            "[464474.50, 474474.50, 535208.14, 550000.00, 560000.00] |",
            vcpu_report,
        )
        self.assertEqual(
            ci_perf_report.render_benchmarks(vcpu_log, self.vcpu_id),
            [{"name": "vcpu-perf/blocks_per_second", "unit": "blocks/s", "value": 535208.14}],
        )

        task_log = self.task_log()
        task_report = ci_perf_report.render_report(self.task_id, self.task_name, task_log)
        self.assertIn("#### Task switch cycles (PMU, no GPIO)", task_report)
        self.assertIn("| 0 | 5000000 | 650 | 617 | 4700 |", task_report)
        task_metrics = ci_perf_report.render_benchmarks(task_log, self.task_id)
        self.assertEqual(len(task_metrics), 30)
        self.assertEqual(
            task_metrics[0],
            {"name": "task-switch-pmu/avg_cycles/index-0", "unit": "cycles", "value": 650.0},
        )
        self.assertEqual(
            task_metrics[-1],
            {"name": "task-switch-pmu/avg_cycles/index-29", "unit": "cycles", "value": 659.0},
        )
        legacy = "\n".join(self.task_guest_lines(pmu=False))
        self.assertEqual(
            {
                metric["name"].split("/", 1)[0]
                for metric in ci_perf_report.render_benchmarks(legacy)
            },
            {"task-switch"},
        )
        self.assertIn(
            "#### Task switch cycles (per group)",
            ci_perf_report.render_report("task-switch", "Legacy", legacy),
        )

    def test_formal_ktest_contract_rejects_host_failure_and_truncation(self):
        task_failure = "\n".join([
            *self.task_guest_lines(),
            "AXVM_TEST_FAILED workload outcome: Err(destroy VMs and join control tasks)",
            "not ok 1 task_switch::tests::fifo_guest_task_switch_measurement # test failed",
            "AXTEST_CASE status=fail module=task_switch::tests "
            "name=fifo_guest_task_switch_measurement reason=test failed",
            "AXTEST_SUMMARY pass=0 fail=1 skip=0 total=1",
        ])
        self.assert_formal_rejected(self.task_id, task_failure)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log, report, output = (
                root / "task.log",
                root / "report.md",
                root / "metrics.json",
            )
            log.write_text(task_failure, encoding="utf-8")
            args = [
                "ci_perf_report.py",
                "--check-id", self.task_id,
                "--check-name", self.task_name,
                "--log", str(log),
                "--output", str(report),
                "--json-output", str(output),
            ]
            stderr = io.StringIO()
            with patch.object(sys, "argv", args), redirect_stderr(stderr):
                self.assertEqual(ci_perf_report.main(), 1)
            self.assertFalse(report.exists())
            self.assertFalse(output.exists())
            self.assertIn("performance report failed", stderr.getvalue())

        summary = "AXTEST_SUMMARY pass=1 fail=0 skip=0 total=1"
        for check_id, base, name in (
            (self.vcpu_id, self.vcpu_log(), self.vcpu_case),
            (self.task_id, self.task_log(), self.task_case),
        ):
            cases = {
                "missing suite": base.removesuffix("\nAXTEST_SUITE_OK"),
                "duplicate suite": base + "\nAXTEST_SUITE_OK",
                "wrong case": base.replace(
                    f"name={name}", f"name={name}_other", 1
                ),
                "summary failure": base.replace(
                    summary, "AXTEST_SUMMARY pass=1 fail=1 skip=0 total=1"
                ),
                "out-of-order": base.replace(
                    f"{summary}\nAXTEST_SUITE_OK",
                    f"AXTEST_SUITE_OK\n{summary}",
                ),
                "host failure": base + "\nAXVM_TEST_FAILED teardown failed",
                "ktap failure": base
                + "\nnot ok 1 vcpu_perf::tests::other # test failed",
            }
            for case_name, log_text in cases.items():
                with self.subTest(check_id=check_id, case=case_name):
                    self.assert_formal_rejected(check_id, log_text)

    def test_formal_vcpu_perf_rejects_incomplete_duplicate_invalid_and_mixed_metrics(self):
        base = self.vcpu_log()
        lines = base.splitlines()
        sample = next(line for line in lines if "VCPU_PERF_SAMPLE index=5 " in line)
        result = next(line for line in lines if "VCPU_PERF_RESULT " in line)
        sample_lines = [line for line in lines if "VCPU_PERF_SAMPLE " in line]
        swapped_samples = (
            base.replace(sample_lines[2], "__SAMPLE_2__")
            .replace(sample_lines[3], sample_lines[2])
            .replace("__SAMPLE_2__", sample_lines[3])
        )
        cases = {
            "missing load ready": "\n".join(
                line for line in lines if "VCPU_PERF_LOAD_READY " not in line
            ),
            "wrong load cpu": base.replace("cpu=0", "cpu=1", 1),
            "missing sample": "\n".join(
                line for line in lines if "VCPU_PERF_SAMPLE index=5 " not in line
            ),
            "duplicate sample": "\n".join([*lines, sample]),
            "out-of-order sample": swapped_samples,
            "zero blocks": base.replace("blocks=1000000 ", "blocks=0 ", 1),
            "zero elapsed": base.replace(
                "elapsed_ns=3000000000 ", "elapsed_ns=0 ", 1
            ),
            "missing done": "\n".join(
                line for line in lines if "VCPU_PERF_DONE " not in line
            ),
            "wrong window count": base.replace("windows=5", "windows=4", 1),
            "huge window count": base.replace(
                "windows=5", "windows=999999999999999999999", 1
            ),
            "missing result": "\n".join(
                line for line in lines if "VCPU_PERF_RESULT " not in line
            ),
            "duplicate result": "\n".join([*lines, result]),
            "short samples": base.replace(", 560000.00", "", 1),
            "negative rate": base.replace(
                "blocks_per_second=535208.14", "blocks_per_second=-1", 1
            ),
            "non-positive sample": base.replace("[464474.50", "[-1", 1),
            "non-finite rate": base.replace("535208.14", "NaN", 1),
            "missing field": base.replace("baseline=364822.00 ", "", 1),
            "missing guest pass": "\n".join(
                line for line in lines if line != "VCPU_PERF_PASS"
            ),
            "host before done": self.move_host_before(base, "VCPU_PERF_DONE"),
            "guest failure": base + "\nVCPU_PERF_FAIL reason=test",
            "mixed ivshmem": base + "\nAXVISOR_IVSHMEM_BENCH_RESULT=PASS cases=1",
            "mixed starry": base + "\nBLOCK_BENCH_RESULT op=read round=1 mib_s=1",
            "mixed task profile": base + "\nTASK_SWITCH_PROFILE=pmu",
        }
        self.assert_cases_rejected(self.vcpu_id, cases)

    def test_formal_task_switch_rejects_incomplete_duplicate_invalid_and_mixed_metrics(self):
        base = self.task_log()
        lines = base.splitlines()
        group = next(
            line for line in lines if "GROUP_SUMMARY index=0 " in line
        )
        group_lines = [line for line in lines if "GROUP_SUMMARY " in line]
        swapped_groups = (
            base.replace(group_lines[0], "__GROUP_0__")
            .replace(group_lines[1], group_lines[0])
            .replace("__GROUP_0__", group_lines[1])
        )
        without_profile = base.replace("TASK_SWITCH_PROFILE=pmu\n", "", 1)
        cases = {
            "missing profile": without_profile,
            "wrong profile": base.replace(
                "TASK_SWITCH_PROFILE=pmu", "TASK_SWITCH_PROFILE=gpio", 1
            ),
            "duplicate profile": base + "\nTASK_SWITCH_PROFILE=pmu",
            "out-of-order profile": without_profile.replace(
                group + "\n",
                group + "\nTASK_SWITCH_PROFILE=pmu\n",
                1,
            ),
            "missing group": "\n".join(
                line for line in lines if "GROUP_SUMMARY index=29 " not in line
            ),
            "duplicate group": "\n".join([*lines, group]),
            "out-of-order group": swapped_groups,
            "out-of-range index": base.replace("index=29 ", "index=30 ", 1),
            "zero switch samples": base.replace(
                "samples_per_direction=5000000 ",
                "samples_per_direction=0 ",
                1,
            ),
            "zero pmu cycles": base.replace("avg_cycles=650 ", "avg_cycles=0 ", 1),
            "missing summary": "\n".join(
                line for line in lines if "TASK_SWITCH_SUMMARY " not in line
            ),
            "round mismatch": base.replace("rounds=30", "rounds=29", 1),
            "huge round count": base.replace(
                "rounds=30", "rounds=999999999999999999999", 1
            ),
            "zero summary load": base.replace(
                "samples_per_round=10000000", "samples_per_round=0", 1
            ),
            "missing bencher end": "\n".join(
                line for line in lines if not line.endswith("Bencher end")
            ),
            "host before bencher": self.move_host_before(base, "Bencher end"),
            "invalid avg cycles": base.replace(
                "avg_cycles=650 ", "avg_cycles=abc ", 1
            ),
            "invalid cycle range": base.replace(
                "max_cycles=4700", "max_cycles=600", 1
            ),
            "missing group field": base.replace("min_cycles=617 ", "", 1),
            "mixed vcpu": base
            + "\nVCPU_PERF_SAMPLE index=0 blocks=1 elapsed_ns=1 "
            "timer_wakes=0 checksum=0",
            "mixed starry": base + "\nBLOCK_BENCH_RESULT op=read round=1 mib_s=1",
        }
        self.assert_cases_rejected(self.task_id, cases)


class StarryPairedPerformanceTests(unittest.TestCase):
    check_id = "starry-performance-sysbench"
    check_name = "Starry performance · sysbench matrix"
    case = "benchmark/sysbench"

    def sysbench_segment(
        self,
        rate=100,
        *,
        seconds=3,
        cpus=None,
        mode="matrix",
        bundle="a" * 64,
    ):
        if cpus is None:
            cpus = 8 if mode == "board" else 4
        affinity = " ".join(str(cpu) for cpu in range(cpus)) if mode == "board" else "unprobed"
        lines = [
            f"SYSBENCH_BEGIN schema=1 mode={mode} seconds={seconds} prime=20000 cpus={cpus}",
            "ENV uname=Linux test-host",
            f"ENV affinity={affinity}",
        ]
        if mode == "board":
            lines.append(f"ENV bundle_sha256={bundle}")
        cases = []
        if mode == "board":
            for cpu in affinity.split():
                cases.extend((f"probe-{cpu}", f"membw-{cpu}", f"pinned-{cpu}"))
        cases.extend(f"cpu-{n}" for n in (1, 2, 4, 8) if n <= cpus)
        cases.extend(("threads", "mutex", "memory"))
        for case in cases:
            lines.append(f"CASE_BEGIN {case}")
            if case.startswith("probe-"):
                cpu = case.removeprefix("probe-")
                lines.append(
                    f"CPUPROBE req={cpu} landed={cpu} iters=16000000 "
                    f"sec=0.125155346 ips={rate * 1000000} sink=282be88e4d8266ce"
                )
            elif case.startswith("membw-"):
                cpu = case.removeprefix("membw-")
                lines.append(
                    f"MEMBW core={cpu} landed={cpu} mb=32 firsttouch_s=0.01 "
                    f"memcpy_GBps={rate / 10:.6f} "
                    f"read_GBps={rate / 5:.6f} acc=8080808080800000"
                )
            elif case == "memory":
                lines.extend([
                    f"Total operations: 256 ( {rate:.2f} per second)",
                    f"256.00 MiB transferred ({rate:.2f} MiB/sec)",
                    f"total time: {seconds}.0009s",
                    "total number of events: 256",
                ])
            elif case.startswith(("cpu-", "pinned-")):
                lines.extend([
                    f"total number of events: {rate * seconds}",
                    f"total time: {seconds}.0009s",
                    f"events per second: {rate:.2f}",
                    f"METRIC {case} events_per_second {rate:.2f}",
                ])
            else:
                lines.extend([
                    f"total number of events: {rate * seconds}",
                    f"total time: {seconds}.0009s",
                ])
            lines.append(f"CASE_END {case}")
        lines.append("SYSBENCH_DONE")
        return lines

    def paired_log(self, linux_lines, starry_lines, *, case=None):
        case = case or self.case
        return "\n".join([
            f"TG_BENCH_BEGIN os=linux case={case}",
            *linux_lines,
            f"TG_BENCH_END os=linux case={case}",
            f"TG_BENCH_BEGIN os=starry case={case}",
            *starry_lines,
            f"TG_BENCH_END os=starry case={case}",
            "",
        ])

    def tennis_segment(self, scale=1, *, warmup=True):
        runs, images = 5, 3
        stages = {
            "decode": 10,
            "resize": 20,
            "preprocess": 30,
            "forward": 40,
            "postprocess": 50,
            "total": 120,
        }
        lines = ["AKARS_TENNIS_PIPELINE mode=software"]
        if warmup:
            lines.append(f"AKARS_TENNIS_WARMUP_DONE runs=1 images={images}")
        for run in range(1, runs + 1):
            for image in range(images):
                path = f"validation/tennis-ball-{image}.jpg"
                lines.extend([
                    f"AKARS_TENNIS_RESULT image={image} path={path} "
                    f"detections=1 run={run}",
                    f"AKARS_TENNIS_DET image={image} cls=0 class=tennis_ball "
                    "score_q10000=9531 confidence_percent=95.31 left=10 top=20 "
                    f"right=30 bottom=40 run={run}",
                    f"AKARS_TENNIS_TIMING image={image} pipeline=software "
                    f"preprocess_us={stages['preprocess'] * scale} "
                    f"forward_us={stages['forward'] * scale} "
                    f"postprocess_us={stages['postprocess'] * scale} "
                    f"total_us={stages['total'] * scale} run={run} "
                    f"decode_us={stages['decode'] * scale} "
                    f"resize_us={stages['resize'] * scale}",
                ])
        lines.append(f"AKARS_TENNIS_VALIDATE_PASS images={images}")
        timing_fields = " ".join(
            f"{stage}_us_{stat}={(value + offset) * scale}"
            for stage, value in stages.items()
            for stat, offset in (("avg", 2), ("p50", 0), ("p95", 4))
        )
        lines.append(
            f"AKARS_TENNIS_BENCH_RESULT pipeline=software "
            f"measured_runs={runs} images={images} samples={runs * images} "
            f"{timing_fields}"
        )
        return lines

    def test_formal_pair_emits_paired_starry_and_prefixed_linux_metrics(self):
        log_text = self.paired_log(
            self.sysbench_segment(50), self.sysbench_segment(100)
        )
        report = ci_perf_report.render_report(self.check_id, self.check_name, log_text)
        self.assertIn("#### Starry benchmark metrics", report)
        self.assertIn("| name | unit | Starry | Linux | Starry / Linux |", report)
        self.assertIn("| sysbench/cpu-1 | events/s | 100.0 | 50.0 | 2.0000 |", report)
        self.assertIn("Ratio = Starry / Linux; ratio is blank when Linux = 0.", report)

        metrics = ci_perf_report.render_benchmarks(log_text, self.check_id)
        self.assertEqual(len(metrics), 6)
        self.assertEqual(
            [metric["name"] for metric in metrics],
            [
                "sysbench/cpu-1",
                "linux/sysbench/cpu-1",
                "sysbench/cpu-2",
                "linux/sysbench/cpu-2",
                "sysbench/cpu-4",
                "linux/sysbench/cpu-4",
            ],
        )
        self.assertEqual(metrics[0]["value"], 100.0)
        self.assertEqual(metrics[1]["value"], 50.0)
        self.assertEqual({metric["unit"] for metric in metrics}, {"events/s"})

    def test_formal_pair_leaves_ratio_empty_when_linux_value_is_zero(self):
        linux = [
            line.replace(
                "METRIC cpu-1 events_per_second 50.00",
                "METRIC cpu-1 events_per_second 0.00",
            )
            for line in self.sysbench_segment(50)
        ]
        log_text = self.paired_log(
            linux, self.sysbench_segment(100)
        )
        report = ci_perf_report.render_report(self.check_id, self.check_name, log_text)
        self.assertIn("| sysbench/cpu-1 | events/s | 100.0 | 0.0 |  |", report)
        self.assertNotIn("inf", report.lower())
        self.assertNotIn("nan", report.lower())

    def test_formal_pair_rejects_marker_failure_sample_and_workload_violations(self):
        linux = self.sysbench_segment(50)
        starry = self.sysbench_segment(100)
        valid = self.paired_log(linux, starry)
        self.assertIsNotNone(ci_perf_report.render_report(self.check_id, self.check_name, valid))

        cases = {
            "malformed linux begin": valid.replace(
                f"TG_BENCH_BEGIN os=linux case={self.case}",
                "TG_BENCH_BEGIN os=linux",
                1,
            ),
            "missing linux end": valid.replace(
                f"TG_BENCH_END os=linux case={self.case}\n", "", 1
            ),
            "missing starry begin": valid.replace(
                f"TG_BENCH_BEGIN os=starry case={self.case}\n", "", 1
            ),
            "duplicate marker": valid + f"TG_BENCH_END os=starry case={self.case}\n",
            "wrong marker case": self.paired_log(
                linux, starry, case="benchmark/qemu/ltp-hackbench"
            ),
            "single-sided formal log": "\n".join(starry) + "\n",
            "failure in segment": self.paired_log(
                ["SYSBENCH_FAILED case=cpu-1", *linux], starry
            ),
            "non-finite metric": self.paired_log(
                [
                    line.replace("events_per_second 50.00", "events_per_second nan")
                    for line in linux
                ],
                starry,
            ),
            "duplicate metric": self.paired_log(
                [
                    *linux[:linux.index("METRIC cpu-1 events_per_second 50.00")],
                    "METRIC cpu-1 events_per_second 50.00",
                    *linux[linux.index("METRIC cpu-1 events_per_second 50.00"):],
                ],
                starry,
            ),
            "partial case set": self.paired_log(
                [
                    line for line in linux
                    if not line.startswith(("CASE_BEGIN memory", "CASE_END memory"))
                    and "memory" not in line
                ],
                starry,
            ),
            "both sides partial case set": self.paired_log(
                [line for line in linux if "memory" not in line],
                [line for line in starry if "memory" not in line],
            ),
            "linux wrapper failure": self.paired_log(
                ["LINUX_RT_SYSBENCH_FAILED status=1", *linux], starry
            ),
            "different workload": self.paired_log(
                self.sysbench_segment(50, seconds=5), starry
            ),
        }
        for name, log_text in cases.items():
            with self.subTest(name=name):
                with self.assertRaises(ValueError):
                    ci_perf_report.render_report(self.check_id, self.check_name, log_text)
                with self.assertRaises(ValueError):
                    ci_perf_report.render_benchmarks(log_text, self.check_id)

        wrong_order = "\n".join([
            f"TG_BENCH_BEGIN os=starry case={self.case}",
            *starry,
            f"TG_BENCH_END os=starry case={self.case}",
            f"TG_BENCH_BEGIN os=linux case={self.case}",
            *linux,
            f"TG_BENCH_END os=linux case={self.case}",
        ])
        crossed = "\n".join([
            f"TG_BENCH_BEGIN os=linux case={self.case}",
            f"TG_BENCH_BEGIN os=starry case={self.case}",
            *linux,
            f"TG_BENCH_END os=linux case={self.case}",
            *starry,
            f"TG_BENCH_END os=starry case={self.case}",
        ])
        for name, log_text in (("wrong order", wrong_order), ("crossed", crossed)):
            with self.subTest(name=name), self.assertRaises(ValueError):
                ci_perf_report.render_report(self.check_id, self.check_name, log_text)

        with self.assertRaisesRegex(ValueError, "unsupported formal Starry performance check"):
            ci_perf_report.render_benchmarks(valid, "starry-performance-unknown")

    def test_cli_does_not_write_partial_files_for_incomplete_formal_pair(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "benchmark.log"
            report = root / "report.md"
            output = root / "metrics.json"
            log.write_text("\n".join(self.sysbench_segment(100)) + "\n", encoding="utf-8")
            args = [
                "ci_perf_report.py",
                "--check-id", self.check_id,
                "--check-name", self.check_name,
                "--log", str(log),
                "--output", str(report),
                "--json-output", str(output),
            ]
            stderr = io.StringIO()
            with patch.object(sys, "argv", args), redirect_stderr(stderr):
                self.assertEqual(ci_perf_report.main(), 1)
            self.assertFalse(report.exists())
            self.assertFalse(output.exists())
            self.assertIn("performance report failed", stderr.getvalue())

    def test_cli_reuses_single_parse_for_report_and_json(self):
        log_text = self.paired_log(
            self.sysbench_segment(50), self.sysbench_segment(100)
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "benchmark.log"
            report = root / "report.md"
            output = root / "metrics.json"
            log.write_text(log_text, encoding="utf-8")
            args = [
                "ci_perf_report.py",
                "--check-id", self.check_id,
                "--check-name", self.check_name,
                "--log", str(log),
                "--output", str(report),
                "--json-output", str(output),
            ]
            with (
                patch.object(sys, "argv", args),
                patch.object(
                    ci_perf_report,
                    "_parse_report_data",
                    wraps=ci_perf_report._parse_report_data,
                ) as parse,
            ):
                self.assertEqual(ci_perf_report.main(), 0)
            parse.assert_called_once_with(self.check_id, log_text)
            self.assertTrue(report.exists())
            self.assertTrue(output.exists())

    def test_ansi_output_and_echoed_log_text_do_not_change_metrics(self):
        linux = self.sysbench_segment(50)
        starry = self.sysbench_segment(100)

        def colored(line):
            return f"\x1b[0m{line}\x1b[0m"

        log_text = "\n".join([
            colored(f"TG_BENCH_BEGIN os=linux case={self.case}"),
            colored("TG_BENCH_LINUX_READY=Linux root@linux:~#"),
            colored("boot log: METRIC cpu-1 events_per_second 999.00"),
            *(colored(line) for line in linux),
            colored("[axbuild] qemu run benchmark/sysbench done"),
            colored(f"TG_BENCH_END os=linux case={self.case}"),
            colored(f"TG_BENCH_BEGIN os=starry case={self.case}"),
            *(colored(line) for line in starry),
            colored(f"TG_BENCH_END os=starry case={self.case}"),
            "",
        ])
        metrics = ci_perf_report.render_benchmarks(log_text, self.check_id)
        by_name = {metric["name"]: metric for metric in metrics}
        self.assertEqual(by_name["sysbench/cpu-1"]["value"], 100.0)
        self.assertEqual(by_name["linux/sysbench/cpu-1"]["value"], 50.0)
        report = ci_perf_report.render_report(self.check_id, self.check_name, log_text)
        self.assertIn(
            "| sysbench/cpu-1 | events/s | 100.0 | 50.0 | 2.0000 |",
            report,
        )

        single_side = colored("BLOCK_BENCH_RESULT op=read round=5 mib_s=123.4")
        self.assertEqual(
            ci_perf_report.render_benchmarks(single_side),
            [{"name": "block-io/read", "unit": "MiB/s", "value": 123.4}],
        )

    def test_manual_sysbench_board_pair_uses_board_namespace_and_mode(self):
        board_id = "starry-performance-sysbench-board"
        board_log = self.paired_log(
            self.sysbench_segment(50, mode="board"),
            self.sysbench_segment(100, mode="board"),
        )
        report = ci_perf_report.render_report(
            board_id, "Starry performance · sysbench board", board_log
        )
        metrics = ci_perf_report.render_benchmarks(board_log, board_id)
        names = {metric["name"] for metric in metrics}
        self.assertEqual(len(metrics), 24)
        self.assertIn("sysbench-board/pinned-0", names)
        self.assertIn("linux/sysbench-board/cpu-8", names)
        self.assertFalse(
            any(
                name.startswith(("sysbench/", "linux/sysbench/"))
                for name in names
            )
        )
        self.assertIn(
            "| sysbench-board/cpu-1 | events/s | 100.0 | 50.0 | 2.0000 |",
            report,
        )

        auto_metrics = ci_perf_report.render_benchmarks(board_log)
        self.assertEqual(len(auto_metrics), 24)
        self.assertIn("sysbench-board/cpu-1", {m["name"] for m in auto_metrics})

        matrix_log = self.paired_log(
            self.sysbench_segment(50), self.sysbench_segment(100)
        )
        for check_id, log_text in (
            (self.check_id, board_log),
            (board_id, matrix_log),
        ):
            with self.subTest(check_id=check_id):
                with self.assertRaises(ValueError):
                    ci_perf_report.render_report(check_id, "Sysbench", log_text)
                with self.assertRaises(ValueError):
                    ci_perf_report.render_benchmarks(log_text, check_id)

    def test_manual_sysbench_board_rejects_protocol_and_workload_violations(self):
        board_id = "starry-performance-sysbench-board"
        linux = self.sysbench_segment(50, mode="board")
        starry = self.sysbench_segment(100, mode="board")
        matrix_linux = self.sysbench_segment(50)
        matrix_starry = self.sysbench_segment(100)
        board_threads = list(starry)
        board_threads.insert(
            board_threads.index("CASE_BEGIN threads") + 1,
            "METRIC threads events_per_second 100.00",
        )
        matrix_threads = list(matrix_linux)
        matrix_threads.insert(
            matrix_threads.index("CASE_BEGIN threads") + 1,
            "METRIC threads events_per_second 50.00",
        )
        cases = {
            "bundle mismatch": (
                board_id,
                self.paired_log(
                    linux,
                    self.sysbench_segment(100, mode="board", bundle="b" * 64),
                ),
            ),
            "affinity mismatch": (
                board_id,
                self.paired_log(
                    linux,
                    [
                        line.replace(
                            "ENV affinity=0 1 2 3 4 5 6 7",
                            "ENV affinity=1 0 2 3 4 5 6 7",
                        )
                        for line in starry
                    ],
                ),
            ),
            "missing pinned metric": (
                board_id,
                self.paired_log(
                    linux,
                    [
                        line
                        for line in starry
                        if line != "METRIC pinned-0 events_per_second 100.00"
                    ],
                ),
            ),
            "missing CPU metric": (
                board_id,
                self.paired_log(
                    linux,
                    [
                        line
                        for line in starry
                        if line != "METRIC cpu-1 events_per_second 100.00"
                    ],
                ),
            ),
            "unexpected board threads metric": (
                board_id,
                self.paired_log(linux, board_threads),
            ),
            "incomplete board case set": (
                board_id,
                self.paired_log(
                    linux,
                    [
                        line
                        for line in starry
                        if not line.startswith(
                            ("CASE_BEGIN memory", "CASE_END memory")
                        )
                    ],
                ),
            ),
            "missing completion": (
                board_id,
                self.paired_log(
                    linux,
                    [line for line in starry if line != "SYSBENCH_DONE"],
                ),
            ),
            "missing matrix CPU metric": (
                self.check_id,
                self.paired_log(
                    [
                        line
                        for line in matrix_linux
                        if line != "METRIC cpu-1 events_per_second 50.00"
                    ],
                    matrix_starry,
                ),
            ),
            "unexpected matrix threads metric": (
                self.check_id,
                self.paired_log(matrix_threads, matrix_starry),
            ),
        }
        for name, (check_id, log_text) in cases.items():
            with self.subTest(name=name):
                with self.assertRaises(ValueError):
                    ci_perf_report.render_report(check_id, "Sysbench", log_text)
                with self.assertRaises(ValueError):
                    ci_perf_report.render_benchmarks(log_text, check_id)

    def test_tg_bench_boundaries_never_fall_back_to_generic(self):
        linux = self.sysbench_segment(50)
        starry = self.sysbench_segment(100)
        valid = self.paired_log(linux, starry)
        single_side = "\n".join([
            f"TG_BENCH_BEGIN os=linux case={self.case}",
            *linux,
            f"TG_BENCH_END os=linux case={self.case}",
            "",
        ])
        block_bad = self.paired_log(
            ["BLOCK_BENCH_MISMATCH phase=read"],
            ["BLOCK_BENCH_RESULT op=read round=5 mib_s=1"],
            case="benchmark/block-io-bench",
        )
        for check_id, log_text in (
            ("manual", valid),
            ("manual", single_side),
            (self.check_id, single_side),
            ("manual", block_bad),
        ):
            with self.subTest(check_id=check_id, log=log_text[:40]):
                with self.assertRaises(ValueError):
                    ci_perf_report.render_report(check_id, "Manual", log_text)
                with self.assertRaises(ValueError):
                    ci_perf_report.render_benchmarks(log_text, check_id)

        with self.assertRaises(ValueError):
            ci_perf_report.render_starry_benchmarks(valid)
        with self.assertRaises(ValueError):
            ci_perf_report.render_benchmarks(single_side)
        with self.assertRaises(ValueError):
            ci_perf_report.render_benchmarks(block_bad)
        with self.assertRaises(ValueError):
            ci_perf_report.render_benchmarks(
                self.paired_log(linux, starry, case="benchmark/unknown")
            )

        auto = ci_perf_report.render_benchmarks(valid)
        self.assertEqual(len(auto), 6)
        self.assertEqual(auto[0]["name"], "sysbench/cpu-1")
        self.assertIn("linux/sysbench/cpu-1", {metric["name"] for metric in auto})

    def test_manual_tennis_yolo_pair_validates_inference_loop(self):
        manual_id = "starry-performance-aka00-tennis-yolo"
        case = "benchmark/aka00-tennis-yolo"
        log_text = self.paired_log(
            self.tennis_segment(1), self.tennis_segment(2), case=case
        )
        report = ci_perf_report.render_report(manual_id, "Tennis YOLO", log_text)
        metrics = ci_perf_report.render_benchmarks(log_text, manual_id)
        names = {metric["name"] for metric in metrics}
        self.assertEqual(len(metrics), 12)
        self.assertIn(
            "| tennis-yolo/decode_us_p50 | us | 20.0 | 10.0 | 2.0000 |",
            report,
        )
        self.assertIn("tennis-yolo/total_us_p50", names)
        self.assertIn("linux/tennis-yolo/forward_us_p50", names)

        auto_metrics = ci_perf_report.render_benchmarks(log_text)
        self.assertEqual(len(auto_metrics), 12)
        self.assertEqual(auto_metrics[0]["name"], "tennis-yolo/decode_us_p50")

    def test_manual_tennis_yolo_rejects_incomplete_or_failed_inference(self):
        manual_id = "starry-performance-aka00-tennis-yolo"
        case = "benchmark/aka00-tennis-yolo"
        linux = self.tennis_segment(1)
        starry = self.tennis_segment(2)
        detection = next(
            line for line in starry if line.startswith("AKARS_TENNIS_DET ")
        )
        timing = next(
            line for line in starry if line.startswith("AKARS_TENNIS_TIMING ")
        )
        without_detection = list(starry)
        without_detection.remove(detection)
        without_timing = list(starry)
        without_timing.remove(timing)
        bench_line = next(
            line for line in starry if line.startswith("AKARS_TENNIS_BENCH_RESULT ")
        )
        cases = {
            "pipeline mismatch": self.paired_log(
                linux,
                ["AKARS_TENNIS_PIPELINE mode=jpu scale=half", *starry[1:]],
                case=case,
            ),
            "missing warmup": self.paired_log(
                linux, self.tennis_segment(2, warmup=False), case=case
            ),
            "missing validation": self.paired_log(
                linux,
                [
                    line
                    for line in starry
                    if not line.startswith("AKARS_TENNIS_VALIDATE_PASS ")
                ],
                case=case,
            ),
            "missing detection": self.paired_log(
                linux, without_detection, case=case
            ),
            "missing timing": self.paired_log(linux, without_timing, case=case),
            "detection count mismatch": self.paired_log(
                linux,
                [
                    line.replace("detections=1", "detections=2", 1)
                    if line.startswith("AKARS_TENNIS_RESULT image=0 ")
                    else line
                    for line in starry
                ],
                case=case,
            ),
            "missing p50 field": self.paired_log(
                linux,
                [
                    re.sub(r" total_us_p50=\d+", "", line, count=1)
                    if line == bench_line
                    else line
                    for line in starry
                ],
                case=case,
            ),
            "run out of range": self.paired_log(
                linux,
                [
                    line.replace("run=1", "run=6", 1)
                    if line.startswith("AKARS_TENNIS_RESULT image=0 ")
                    else line
                    for line in starry
                ],
                case=case,
            ),
            "validate failure": self.paired_log(
                linux,
                [*starry, "AKARS_TENNIS_VALIDATE_FAIL reason=test"],
                case=case,
            ),
            "wrapper failure": self.paired_log(
                linux,
                [*starry, "STARRY_AKA00_TENNIS_BENCH_FAILED reason=test"],
                case=case,
            ),
        }
        for name, log_text in cases.items():
            with self.subTest(name=name):
                with self.assertRaises(ValueError):
                    ci_perf_report.render_report(manual_id, "Tennis YOLO", log_text)
                with self.assertRaises(ValueError):
                    ci_perf_report.render_benchmarks(log_text, manual_id)

    def test_block_rw_result_protocol_is_strict_and_works_offline(self):
        check_id = "starry-performance-block-rw-orangepi-5-plus"
        case = "benchmark/block-rw-bench"

        def segment(scale=1):
            return [
                "block-rw-bench: root_device=/dev/mmcblk0 "
                "controller=rk3588-dwcmshc-emmc",
                "block-rw-bench: io_model=buffered-file write_scope=write-syscalls "
                "fsync=false request_bytes=512 max_transfer_bytes=default "
                "boundary_coverage=partial drop_caches= "
                "boundary=full-file-stack-not-raw-request-latency",
                "block-rw-bench: root_device=/dev/mmcblk0 "
                "controller=rk3588-dwcmshc-emmc status=ok",
                "block-rw-bench: io_model=buffered-file write_scope=write-syscalls "
                "fsync=false request_bytes=512 max_transfer_bytes=512 "
                "boundary_coverage=partial drop_caches=false "
                "boundary=full-file-stack-not-raw-request-latency",
                "block-rw-bench: case=sector io_size=512 bytes=1024 "
                f"write_mib_s={10 * scale}.0 read_mib_s={8 * scale}.0 "
                "fsync_ms=0 verify=ok",
                "block-rw-bench: result case=sector io_size=512 bytes=1024 operations=2 "
                f"write_bytes_per_sec={1000 * scale} read_bytes_per_sec={800 * scale} "
                f"write_p50_ns={10 * scale} write_p95_ns={20 * scale} "
                f"write_p99_ns={30 * scale} read_p50_ns={11 * scale} "
                f"read_p95_ns={21 * scale} read_p99_ns={31 * scale}",
                "block-rw-bench: case=page io_size=4096 bytes=1024 "
                f"write_mib_s={9 * scale}.0 read_mib_s={7 * scale}.0 "
                "fsync_ms=0 verify=ok",
                "block-rw-bench: result case=page io_size=4096 bytes=1024 operations=2 "
                f"write_bytes_per_sec={900 * scale} read_bytes_per_sec={700 * scale} "
                f"write_p50_ns={40 * scale} write_p95_ns={50 * scale} "
                f"write_p99_ns={60 * scale} read_p50_ns={41 * scale} "
                f"read_p95_ns={51 * scale} read_p99_ns={61 * scale}",
                "block-rw-bench: case=multitask tasks=8 io_size=4096 "
                f"bytes_per_task=1024 elapsed_ms={10 * scale} fsync=false verify=ok",
                "block-rw-bench: done cases=3 status=ok",
                "ORANGEPI_BLOCK_RW_BENCH_PASSED",
            ]

        linux = segment()
        starry = segment(2)
        log_text = self.paired_log(linux, starry, case=case)
        metrics = ci_perf_report.render_benchmarks(log_text, check_id)
        by_name = {metric["name"]: metric for metric in metrics}
        profile = "fsync-false-boundary-partial-request-512-max-transfer-512"
        name = f"block-rw/sector/{profile}/write_bytes_per_sec"
        self.assertEqual(by_name[name], {"name": name, "unit": "B/s", "value": 2000.0})
        self.assertEqual(
            by_name[f"linux/{name}"],
            {"name": f"linux/{name}", "unit": "B/s", "value": 1000.0},
        )
        self.assertIn(f"block-rw/sector/{profile}/write_mib_s", by_name)
        self.assertEqual(by_name[f"block-rw/sector/{profile}/write_mib_s"]["value"], 20.0)
        self.assertIn(f"block-rw/multitask/{profile}/elapsed", by_name)
        report = ci_perf_report.render_report(
            check_id, "Starry performance · OrangePi block I/O", log_text
        )
        self.assertIn(
            f"| {name} | B/s | 2000.0 | 1000.0 | 2.0000 |",
            report,
        )

        # Offline single-sided logs keep their established metric names.
        self.assertEqual(
            {metric["name"] for metric in ci_perf_report.render_benchmarks("\n".join(linux))},
            {metric["name"] for metric in metrics if not metric["name"].startswith("linux/")},
        )

        for name, corrupted in (
            (
                "different workload",
                self.paired_log(
                    [
                        line.replace("max_transfer_bytes=512", "max_transfer_bytes=1024")
                        for line in linux
                    ],
                    starry,
                    case=case,
                ),
            ),
            (
                "missing page result",
                self.paired_log(
                    [
                        line for line in linux
                        if not line.startswith("block-rw-bench: result case=page ")
                    ],
                    starry,
                    case=case,
                ),
            ),
            (
                "missing sector summary",
                self.paired_log(
                    [
                        line for line in linux
                        if not line.startswith("block-rw-bench: case=sector ")
                    ],
                    starry,
                    case=case,
                ),
            ),
            (
                "failed verification",
                self.paired_log(
                    [
                        line.replace("verify=ok", "verify=fail")
                        if line.startswith("block-rw-bench: case=sector ")
                        else line
                        for line in linux
                    ],
                    starry,
                    case=case,
                ),
            ),
            (
                "missing multitask result",
                self.paired_log(
                    [line for line in linux if "case=multitask" not in line],
                    starry,
                    case=case,
                ),
            ),
            (
                "missing completion record",
                self.paired_log(
                    [
                        line for line in linux
                        if not line.startswith("block-rw-bench: done ")
                    ],
                    starry,
                    case=case,
                ),
            ),
        ):
            with self.subTest(name=name), self.assertRaises(ValueError):
                ci_perf_report.render_benchmarks(corrupted, check_id)


class ArceOSComponentReportTests(unittest.TestCase):
    load_id = "arceos-performance-component-load-orangepi-5-plus"
    call_id = "arceos-performance-component-call-orangepi-5-plus"
    check_name = "Board OrangePi 5 Plus · ArceOS component benchmark"
    modules = ("ax-sched-rr", "ax-timer-list", "ax-memory-set", "ax-io", "ax-cpumask")

    def setUp(self):
        self.calls = [
            "component_bench rounds=31 iterations_per_round=100000 "
            "metric=median_paired_batch_mean_per_call_ns",
            "component_minus_inline_median_ns_per_call=-4.902",
            "direct_minus_inline_median_ns_per_call=-3.675",
            "extra_abstraction_median_ns_per_call=-1.227",
            "COMPONENT_BENCH_OK",
        ]
        self.headers = [
            f"component_dynamic_load module={module} format=elf64-aarch64 bytes=8192 rounds=31"
            for module in self.modules
        ]
        # The numeric RR load median is not round 16 or the lexical median.
        # Its sum with the init median (10.002) is not the total median.
        rr = (
            [("9.999", "186.584", "196.583")] * 15
            + [("196.582", "0.001", "196.583")] * 15
            + [("10.000", "0.002", "10.002")]
        )
        timer = [("20.010", "0.003", "20.013")] * 31
        memory = [("30.004", "0.000", "30.004")] + [("30.004", "1.124", "31.128")] * 30
        io = (
            [("50.010", "1.001", "51.011")] * 15
            + [("60.020", "1.002", "61.022")] * 15
            + [("55.005", "1.003", "56.008")]
        )
        # The median load plus the median init (71.510) is not the median total.
        cpumask = (
            [("70.010", "0.500", "70.510")] * 15
            + [("69.990", "1.500", "71.490")] * 15
            + [("80.000", "2.000", "82.000")]
        )
        self.samples = self.make_samples([rr, timer, memory, io, cpumask])
        self.medians = [
            ("ax_sched_rr_dynamic_load_median_us", "10.000"),
            ("ax_sched_rr_dynamic_init_median_us", "0.002"),
            ("ax_sched_rr_dynamic_load_to_ready_median_us", "196.583"),
            ("ax_timer_list_dynamic_load_median_us", "20.010"),
            ("ax_timer_list_dynamic_init_median_us", "0.003"),
            ("ax_timer_list_dynamic_load_to_ready_median_us", "20.013"),
            ("ax_memory_set_dynamic_load_median_us", "30.004"),
            ("ax_memory_set_dynamic_init_median_us", "1.124"),
            ("ax_memory_set_dynamic_load_to_ready_median_us", "31.128"),
            ("ax_io_dynamic_load_median_us", "55.005"),
            ("ax_io_dynamic_init_median_us", "1.002"),
            ("ax_io_dynamic_load_to_ready_median_us", "56.008"),
            ("ax_cpumask_dynamic_load_median_us", "70.010"),
            ("ax_cpumask_dynamic_init_median_us", "1.500"),
            ("ax_cpumask_dynamic_load_to_ready_median_us", "71.490"),
        ]
        self.summary = [f"{name}={value} μs" for name, value in self.medians]
        self.summary.append("COMPONENT_DYNAMIC_LOAD_OK")
        self.lines = [*self.headers, *self.samples, *self.summary]

    def make_samples(self, durations):
        samples = []
        count = len(self.modules)
        for index in range(31):
            start = index % count
            for module in [(start + offset) % count for offset in range(count)]:
                load, init, total = durations[module][index]
                samples.append(
                    f"component_dynamic_sample module={self.modules[module]} round={index + 1} "
                    f"load_us={load} init_us={init} us={total} unit=μs "
                    "base=0xffff000010000000 entry=0xffff000010000abc relocations=3 ready=1"
                )
        return samples

    def constant_duration_lines(self, duration):
        samples = self.make_samples([[(duration, "0.000", duration)] * 31] * len(self.modules))
        summary = []
        for name, _ in self.medians:
            value = "0.000" if "_init_" in name else duration
            summary.append(f"{name}={value} μs")
        return [*self.headers, *samples, *summary, self.summary[-1]]

    def old_four_module_lines(self):
        modules = self.modules[:4]
        headers = [
            f"component_dynamic_load module={module} format=elf64-aarch64 bytes=8192 rounds=31"
            for module in modules
        ]
        samples = []
        for index in range(31):
            for offset in range(4):
                module = modules[(index + offset) % 4]
                samples.append(
                    f"component_dynamic_sample module={module} round={index + 1} "
                    "load_us=1.000 init_us=0.000 us=1.000 unit=μs "
                    "base=0x1000 entry=0x1001 relocations=1 ready=1"
                )
        summary = [
            f"{module.replace('-', '_')}_dynamic_{phase}_median_us="
            f"{'0.000' if phase == 'init' else '1.000'} μs"
            for module in modules
            for phase in ("load", "init", "load_to_ready")
        ]
        return [*headers, *samples, *summary, "COMPONENT_DYNAMIC_LOAD_OK"]

    def assert_invalid_result(self, lines, mode="load"):
        log_text = "\n".join(lines)
        check_id = self.load_id if mode == "load" else self.call_id
        for render in (
            lambda: ci_perf_report.render_report(check_id, self.check_name, log_text),
            lambda: ci_perf_report.render_benchmarks(log_text, check_id),
            lambda: ci_perf_report.render_component_summary(log_text, mode),
        ):
            with self.assertRaisesRegex(ValueError, "ArceOS component benchmark"):
                render()

    def test_performance_report_renders_load_only(self):
        self.assertEqual(len(self.headers), 5)
        self.assertEqual(len(self.samples), 155)
        log_text = "\r\n".join(f"[VM 1] [test_output] {line}" for line in self.lines)
        report = ci_perf_report.render_report(self.load_id, self.check_name, log_text)

        self.assertEqual(report.count("#### "), 1)
        self.assertNotIn("Call overhead", report)
        self.assertIn("#### Dynamic loading (median, μs)", report)
        self.assertIn(
            "| Component | ELF load | Init + check | **To ready** |", report
        )
        for module, load, init, ready in (
            ("ax-sched-rr", "10.000", "0.002", "196.583"),
            ("ax-timer-list", "20.010", "0.003", "20.013"),
            ("ax-memory-set", "30.004", "1.124", "31.128"),
            ("ax-io", "55.005", "1.002", "56.008"),
            ("ax-cpumask", "70.010", "1.500", "71.490"),
        ):
            self.assertIn(f"| {module} | {load} | {init} | **{ready}** |", report)
        self.assertNotIn("ax_sched_rr_dynamic_load_median_us", report)
        self.assertNotIn("COMPONENT_DYNAMIC_LOAD_OK", report)
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text, self.load_id),
            [
                {"name": f"component-bench/{name}", "unit": "μs", "value": float(value)}
                for name, value in self.medians
            ],
        )

    def test_performance_report_renders_call_only(self):
        log_text = "\r\n".join(f"[VM 1] [test_output] {line}" for line in self.calls)
        report = ci_perf_report.render_report(self.call_id, self.check_name, log_text)
        self.assertEqual(report.count("#### "), 1)
        self.assertNotIn("Dynamic loading", report)
        self.assertIn("#### Call overhead (median, ns/call)", report)
        self.assertIn("| Metric | ns/call |", report)
        self.assertIn("| Component - inline | -4.902 |", report)
        self.assertIn("| Direct - inline | -3.675 |", report)
        self.assertIn("| Component - direct | -1.227 |", report)
        # The compact tables replace the machine metric names and status markers.
        self.assertNotIn("ax_sched_rr_dynamic_load_median_us", report)
        self.assertNotIn("component_minus_inline_median_ns_per_call", report)
        self.assertNotIn("COMPONENT_BENCH_OK", report)
        self.assertNotIn("COMPONENT_DYNAMIC_LOAD_OK", report)
        self.assertNotIn("COMPONENT_LOAD_OK", report)
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text, self.call_id),
            [
                {
                    "name": "component-bench/component_minus_inline_median_ns_per_call",
                    "unit": "ns",
                    "value": -4.902,
                },
                {
                    "name": "component-bench/direct_minus_inline_median_ns_per_call",
                    "unit": "ns",
                    "value": -3.675,
                },
                {
                    "name": "component-bench/extra_abstraction_median_ns_per_call",
                    "unit": "ns",
                    "value": -1.227,
                },
            ],
        )

    def test_summary_renders_aligned_measured_medians(self):
        summary = ci_perf_report.render_component_summary("\n".join(self.lines), "load")
        lines = summary.splitlines()
        self.assertEqual(lines[0], "ArceOS  /  OrangePi 5 Plus  ·  1 CPU")
        self.assertEqual(lines[1], "PASS  5 components  ·  31 rounds  ·  155/155 samples")
        self.assertEqual(lines[2], "")
        self.assertEqual(lines[3], "Dynamic loading  ·  median (μs)")
        self.assertNotIn("\x1b", summary)

        header, separator, *rows = lines[4:11]
        self.assertEqual(
            header.split(), ["Component", "ELF", "load", "Init", "+", "check", "To", "ready"]
        )
        self.assertEqual(separator, "-" * len(header))
        self.assertEqual(
            [row.split() for row in rows],
            [
                ["ax-sched-rr", "10.000", "0.002", "196.583"],
                ["ax-timer-list", "20.010", "0.003", "20.013"],
                ["ax-memory-set", "30.004", "1.124", "31.128"],
                ["ax-io", "55.005", "1.002", "56.008"],
                ["ax-cpumask", "70.010", "1.500", "71.490"],
            ],
        )
        for row, value in zip(rows, ("196.583", "20.013", "31.128", "56.008", "71.490")):
            self.assertEqual(len(row), len(header))
            self.assertTrue(row.endswith(f" {value}"))
        self.assertEqual(len(lines), 11)

    def test_call_summary_renders_only_call_medians(self):
        summary = ci_perf_report.render_component_summary("\n".join(self.calls), "call")
        self.assertEqual(
            summary.splitlines(),
            [
                "ArceOS  /  OrangePi 5 Plus  ·  1 CPU",
                "PASS  3 call metrics",
                "",
                "Call overhead  ·  median (ns/call)",
                "Component - inline  -4.902",
                "Direct - inline     -3.675",
                "Component - direct  -1.227",
            ],
        )

    def test_summary_cli_prints_without_writing_files(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log.txt"
            log.write_text("\n".join(self.lines), encoding="utf-8")
            args = ["ci_perf_report.py", "--summary", "--mode", "load", "--log", str(log)]
            stdout = io.StringIO()
            with patch.object(sys, "argv", args), redirect_stdout(stdout):
                self.assertEqual(ci_perf_report.main(), 0)
            self.assertIn("PASS  5 components  ·  31 rounds  ·  155/155 samples", stdout.getvalue())
            self.assertEqual(sorted(path.name for path in Path(directory).iterdir()), ["log.txt"])

    def test_cli_requires_an_unambiguous_mode(self):
        for flags in (
            ["--summary"],
            ["--summary", "--mode", "both"],
            ["--summary", "--mode", "call", "--check-id", self.load_id],
            [
                "--mode", "call", "--check-id", self.load_id,
                "--check-name", self.check_name, "--output", "report.md",
            ],
        ):
            args = ["ci_perf_report.py", "--log", "log.txt", *flags]
            with self.subTest(flags=flags), patch.object(sys, "argv", args):
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                    ci_perf_report.parse_args()
                self.assertEqual(error.exception.code, 2)

    def test_summary_cli_fails_without_samples_and_rejects_output_files(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log.txt"
            log.write_text("\n".join(self.headers), encoding="utf-8")
            args = ["ci_perf_report.py", "--summary", "--mode", "load", "--log", str(log)]
            stdout = io.StringIO()
            stderr = io.StringIO()
            with (
                patch.object(sys, "argv", args),
                redirect_stdout(stdout),
                redirect_stderr(stderr),
            ):
                self.assertEqual(ci_perf_report.main(), 1)
            self.assertNotIn("PASS", stdout.getvalue())
            self.assertIn("ArceOS component benchmark", stderr.getvalue())

            report = Path(directory) / "report.md"
            args.extend(["--output", str(report)])
            with patch.object(sys, "argv", args), redirect_stderr(io.StringIO()) as error:
                with self.assertRaises(SystemExit) as exit_error:
                    ci_perf_report.main()
            self.assertEqual(exit_error.exception.code, 2)
            self.assertIn("--summary does not write", error.getvalue())
            self.assertFalse(report.exists())

    def test_cli_writes_greek_mu_and_numeric_microseconds(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log.txt"
            report = Path(directory) / "report.md"
            output = Path(directory) / "metrics.json"
            log.write_text("\n".join(self.lines), encoding="utf-8")
            args = [
                "ci_perf_report.py", "--check-id", self.load_id, "--check-name", self.check_name,
                "--log", str(log), "--output", str(report), "--json-output", str(output),
            ]
            with patch.object(sys, "argv", args):
                self.assertEqual(ci_perf_report.main(), 0)
            report_text = report.read_text(encoding="utf-8")
            self.assertIn("#### Dynamic loading (median, \u03bcs)", report_text)
            self.assertIn("| ax-sched-rr | 10.000 | 0.002 | **196.583** |", report_text)
            raw_json = output.read_text(encoding="utf-8")
            self.assertIn("\u03bcs", raw_json)
            metrics = json.loads(raw_json)
            self.assertEqual(len(metrics), 15)
            self.assertEqual(metrics[2]["value"], 196.583)
            self.assertEqual(
                metrics[14]["name"], "component-bench/ax_cpumask_dynamic_load_to_ready_median_us"
            )
            self.assertEqual(metrics[14]["value"], 71.490)

    def test_call_cli_checks_id_before_writing_either_file(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log.txt"
            report = Path(directory) / "report.md"
            output = Path(directory) / "metrics.json"
            log.write_text("\n".join(self.calls), encoding="utf-8")
            args = [
                "ci_perf_report.py", "--check-name", self.check_name,
                "--log", str(log), "--output", str(report), "--json-output", str(output),
            ]
            for check_id in (self.load_id, "arceos-performance-component-bench-orangepi-5-plus"):
                with patch.object(sys, "argv", [*args, "--check-id", check_id]):
                    with redirect_stderr(io.StringIO()):
                        self.assertEqual(ci_perf_report.main(), 1)
                self.assertFalse(report.exists())
                self.assertFalse(output.exists())
            with patch.object(sys, "argv", [*args, "--check-id", self.call_id]):
                self.assertEqual(ci_perf_report.main(), 0)
            self.assertIn("#### Call overhead (median, ns/call)", report.read_text(encoding="utf-8"))
            metrics = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual([item["value"] for item in metrics], [-4.902, -3.675, -1.227])
            self.assertEqual({item["unit"] for item in metrics}, {"ns"})

    def test_exact_three_digit_microseconds(self):
        for duration in ("0.001", "0.010", "1.000", "196.580"):
            with self.subTest(duration=duration):
                log = "\n".join(self.constant_duration_lines(duration))
                report = ci_perf_report.render_report(self.load_id, self.check_name, log)
                self.assertIn(f"| ax-sched-rr | {duration} | 0.000 | **{duration}** |", report)
                summary = ci_perf_report.render_component_summary(log, "load")
                rows = summary.splitlines()[4:11]
                self.assertEqual(
                    [row.split() for row in rows[2:]],
                    [["ax-sched-rr", duration, "0.000", duration]]
                    + [
                        [module, duration, "0.000", duration]
                        for module in self.modules[1:]
                    ],
                )
                self.assertTrue(all(len(row) == len(rows[0]) for row in rows))
                metrics = ci_perf_report.render_benchmarks(log, self.load_id)
                self.assertEqual(metrics[-1]["value"], float(duration))

    def test_rejects_incomplete_or_duplicate_results(self):
        for line in [*self.headers, *self.samples[-3:], *self.summary]:
            with self.subTest(missing=line):
                self.assert_invalid_result([item for item in self.lines if item != line])
            with self.subTest(duplicate=line):
                index = self.lines.index(line)
                self.assert_invalid_result([*self.lines[:index], line, *self.lines[index:]])
        for index, line in enumerate(self.calls):
            with self.subTest(missing=line):
                self.assert_invalid_result(self.calls[:index] + self.calls[index + 1:], "call")
            with self.subTest(duplicate=line):
                self.assert_invalid_result([*self.calls[:index], line, *self.calls[index:]], "call")

    def test_rejects_wrong_mode_or_mixed_protocols(self):
        self.assert_invalid_result(self.lines, "call")
        self.assert_invalid_result(self.calls, "load")
        for mode in ("load", "call"):
            for case, records in (
                ("empty", []),
                ("old combined run", self.calls + self.lines),
                ("reverse order", self.lines + self.calls),
                ("stray call header", [self.calls[0], *self.lines]),
                ("stray call metric", [*self.lines, self.calls[2]]),
                ("stray load sample", [self.samples[0], *self.calls]),
                ("stray load median", [*self.calls, self.summary[0]]),
                ("simulated load", [*self.calls, "COMPONENT_LOAD_OK"]),
                ("wrong load marker", [*self.lines[:-1], self.calls[-1]]),
                ("wrong call marker", [*self.calls[:-1], self.summary[-1]]),
            ):
                with self.subTest(mode=mode, case=case):
                    self.assert_invalid_result(records, mode)

    def test_rejects_invalid_call_metrics(self):
        log_text = "\n".join(self.calls)
        for before, after in (
            (self.calls[2], self.calls[1]),
            ("=-4.902", "=NaN"),
            ("=-4.902", "=" + "9" * 400),
            ("rounds=31", "rounds=30"),
            ("COMPONENT_BENCH_OK", "COMPONENT_BENCH_FAILED"),
            ("COMPONENT_BENCH_OK", "COMPONENT_BENCH_OK extra"),
        ):
            with self.subTest(before=before, after=after):
                self.assert_invalid_result(log_text.replace(before, after).splitlines(), "call")

    def test_rejects_failed_or_stale_loads(self):
        legacy_samples = [
            f"component_dynamic_sample round={index} ns=196583 "
            "base=0x1000 entry=0x2000 relocations=2 ready=1"
            for index in range(1, 32)
        ]
        legacy_summary = "ax_sched_rr_dynamic_load_to_ready_median_ns=196583"
        simulated = [
            "component_load rounds=31 metric=median_full_load_to_ready_ns",
            "component_load_to_ready_median_ns=742",
            "COMPONENT_LOAD_OK",
        ]
        cases = {
            "calls only": self.calls,
            "old four-module log": self.old_four_module_lines(),
            "ax-net instead of ax-io": [
                line.replace("ax-io", "ax-net").replace("ax_io", "ax_net")
                for line in self.lines
            ],
            "ax-net instead of ax-cpumask": [
                line.replace("ax-cpumask", "ax-net").replace("ax_cpumask", "ax_net")
                for line in self.lines
            ],
            "ax-cpumask dropped from headers": [
                line for line in self.lines if line != self.headers[4]
            ],
            "old ns log": [self.headers[0], *legacy_samples, legacy_summary, self.summary[-1]],
            "single RR log": [
                self.headers[0],
                *(f"component_dynamic_sample round={index} us=196.583 unit=μs "
                  "base=0x1000 entry=0x2000 relocations=2 ready=1" for index in range(1, 32)),
                self.summary[2], self.summary[-1],
            ],
            "extra ns median": [*self.lines, legacy_summary],
            "extra ns sample": [*self.lines, legacy_samples[0]],
            "unexpected module": [*self.lines, "ax_unknown_dynamic_load_median_us=1.234 μs"],
            "simulated load": self.calls + simulated,
            "old marker": [*self.lines[:-1], "COMPONENT_LOAD_OK"],
            "mixed logs": self.lines + simulated,
            "failure marker": [*self.lines, "COMPONENT_DYNAMIC_LOAD_FAILED"],
            "markers only": ["COMPONENT_BENCH_OK", "COMPONENT_DYNAMIC_LOAD_OK"],
            "missing samples": [*self.headers, *self.summary],
            "early success": [*self.lines[:-2], self.summary[-1], self.summary[-2]],
            "header order": [*reversed(self.headers), *self.samples, *self.summary],
            "summary order": [*self.lines[:-16], *reversed(self.summary[:-1]), self.summary[-1]],
            "no rotation in round 2": [
                *self.headers, *self.samples[:5], *self.samples[6:10],
                self.samples[5], *self.samples[10:], *self.summary,
            ],
            "no rotation in round 4": [
                *self.headers, *self.samples[:15], *self.samples[16:20],
                self.samples[15], *self.samples[20:], *self.summary,
            ],
            "no rotation in round 5": [
                *self.headers, *self.samples[:20], *self.samples[21:25],
                self.samples[20], *self.samples[25:], *self.summary,
            ],
            "duplicate module in round 2": [
                *self.headers, *self.samples[:5], self.samples[5],
                *self.samples[5:], *self.summary,
            ],
        }
        for case, lines in cases.items():
            with self.subTest(case=case):
                self.assert_invalid_result(lines)

    def test_rejects_unrepresentable_numeric_json_median(self):
        self.assert_invalid_result(self.constant_duration_lines("9007199254740992.001"))

    def test_recomputes_all_fifteen_medians_independently(self):
        for name, value in self.medians:
            with self.subTest(metric=name):
                wrong = f"{name}={float(value) + 0.001:.3f} μs"
                self.assert_invalid_result([
                    wrong if line.startswith(f"{name}=") else line for line in self.lines
                ])

    def test_rejects_invalid_fields_and_inconsistent_median(self):
        cases = [
            ("module=ax-sched-rr", "module=ax-sched-fifo"),
            ("elf64-aarch64", "elf64-riscv"),
            ("bytes=8192", "bytes=0"),
            ("bytes=8192", "bytes=1.5"),
            ("bytes=8192 rounds=31", "bytes=8192 rounds=30"),
            ("round=1 ", "round=2 "),
            ("round=31 ", "round=32 "),
            ("module=ax-memory-set round=3 ", "module=ax-memory-map round=3 "),
            ("module=ax-timer-list round=2 ", "round=2 "),
            ("load_us=9.999 init_us=186.584", "load_us=0.000 init_us=196.583"),
            ("load_us=9.999 init_us=186.584", "load_us=196.584 init_us=-0.001"),
            ("init_us=186.584", "init_us=186.585"),
            ("init_us=186.584 ", ""),
            ("init_us=186.584", "init_ns=186584"),
            ("init_us=0.000", "init_us=0.00"),
            ("load_us=9.999", "load_ns=9999"),
            (" us=196.583 ", " us=0.000 "),
            (" us=196.583 ", " us=196.584 "),
            (" us=196.583 ", " us=196.5830 "),
            ("us=9.999 ", "us=0.000 "),
            ("us=9.999 ", "us=-9.999 "),
            ("us=9.999 ", "us=09.999 "),
            ("us=9.999 ", "us=9 "),
            ("us=9.999 ", "us=9.99 "),
            ("us=9.999 ", "us=9.9990 "),
            ("us=196.583 unit=μs ", "ns=196583 "),
            ("unit=μs ", ""),
            ("unit=μs", "unit=us"),
            ("unit=μs", "unit=\u00b5s"),
            ("unit=μs", "unit=ns"),
            ("unit=μs", "unit=μs ns=9999"),
            ("base=0xffff000010000000", "base=0x0"),
            ("entry=0xffff000010000abc", "entry=0x0"),
            ("entry=0xffff000010000abc", "entry=0xfffff000010000abc"),
            ("entry=0xffff000010000abc", "entry=0xffff000010000ABC"),
            ("entry=0xffff000010000abc", "entry=0x4"),
            ("relocations=3", "relocations=0"),
            ("ready=1", "ready=0"),
            ("ready=1", "ready=1 ready=0"),
            ("ax_memory_set_dynamic_init", "ax_timer_list_dynamic_init"),
            ("ax_timer_list_dynamic_load_median", "ax_timer_list_dynamic_init_median"),
            ("median_us=196.583", "median_us=10.002"),
            ("median_us=196.583 μs", "median_ns=196583"),
            ("median_us=196.583 μs", "median_us=196.583"),
            ("median_us=196.583 μs", "median_us=196.583 us"),
            ("median_us=196.583 μs", "median_us=196.583 \u00b5s"),
            ("median_us=196.583 μs", "median_us=196.583 ns"),
            ("median_us=196.583", "median_us=196.5830"),
            ("median_us=196.583", "median_us=196.584"),
            ("module=ax-io", "module=ax-net"),
            ("ax_io_dynamic", "ax_net_dynamic"),
            ("ax_cpumask_dynamic_load", "ax_io_dynamic_load"),
            ("ax_cpumask_dynamic_load_to_ready_median_us=71.490",
             "ax_cpumask_dynamic_load_to_ready_median_us=71.510"),
            ("COMPONENT_DYNAMIC_LOAD_OK", "COMPONENT_DYNAMIC_LOAD_OK extra"),
        ]
        log_text = "\n".join(self.lines)
        for before, after in cases:
            with self.subTest(before=before, after=after):
                self.assertIn(before, log_text)
                self.assert_invalid_result(log_text.replace(before, after, 1).splitlines())

    def test_unrelated_metrics_do_not_satisfy_component_check(self):
        unrelated = "VCPU_PERF_RESULT blocks_per_second=1"
        for mode, lines in (("load", self.lines), ("call", self.calls)):
            self.assert_invalid_result([unrelated], mode)
            self.assert_invalid_result([*lines, unrelated], mode)


@unittest.skipUnless(
    shutil.which("bash") and shutil.which("python3"), "requires bash and python3"
)
class ComponentBenchRunScriptTests(unittest.TestCase):
    root = Path(__file__).resolve().parents[2]
    modules = ("ax-sched-rr", "ax-timer-list", "ax-memory-set", "ax-io", "ax-cpumask")

    def target_args(self, mode):
        build, board = {
            "load": ("build-aarch64-unknown-none-softfloat.toml", "board-orangepi-5-plus.toml"),
            "call": ("call-build.toml", "call-board.toml"),
        }[mode]
        return [
            "xtask", "arceos", "board",
            "--config", f"tests/benchmarks/arceos/component-bench/{build}",
            "--board-config", f"tests/benchmarks/arceos/component-bench/{board}",
            "--smp", "1",
        ]

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.workdir = Path(temporary.name)
        app_dir = self.workdir / "tests/benchmarks" / "arceos" / "component-bench"
        app_dir.mkdir(parents=True)
        self.script = app_dir / "run.sh"
        shutil.copy2(self.root / "tests/benchmarks/arceos/component-bench/run.sh", self.script)
        scripts = self.workdir / "tools" / "ci"
        scripts.mkdir(parents=True)
        shutil.copy2(self.root / "tools/ci/ci_perf_report.py", scripts / "ci_perf_report.py")
        self.bin_dir = self.workdir / "bin"
        self.bin_dir.mkdir()
        cargo = self.bin_dir / "cargo"
        cargo.write_text(
            "#!/usr/bin/env bash\n"
            'printf \'%s\\n\' "$@" > "$STUB_ARGS_FILE"\n'
            'cat "$STUB_LOG"\n'
            'exit "${STUB_STATUS:-0}"\n',
            encoding="utf-8",
        )
        cargo.chmod(0o755)
        self.args_file = self.workdir / "args.txt"
        self.stub_log = self.workdir / "stub.log"

    def valid_log(self, mode="load"):
        lines = [
            "[axbuild] cargo build package=arceos-component-bench ...",
            "Allocated board session: orangepi-5-plus slot=1",
            "U-Boot 2025.01 (Jan 01 2025 - 00:00:00 +0000)",
            "Booting kernel with command: dhcp image.fit && bootm",
            "Starting kernel ...",
            "[    0.000000] ArceOS boot: cpu 0 online",
        ]
        if mode == "call":
            return "\n".join([
                *lines,
                "component_bench rounds=31 iterations_per_round=100000 "
                "metric=median_paired_batch_mean_per_call_ns",
                "component_minus_inline_median_ns_per_call=4.902",
                "direct_minus_inline_median_ns_per_call=3.675",
                "extra_abstraction_median_ns_per_call=1.224",
                "COMPONENT_BENCH_OK",
            ])
        lines.extend(
            f"component_dynamic_load module={module} format=elf64-aarch64 bytes=8192 rounds=31"
            for module in self.modules
        )
        for index in range(31):
            start = index % len(self.modules)
            for offset in range(len(self.modules)):
                module = self.modules[(start + offset) % len(self.modules)]
                lines.append(
                    f"component_dynamic_sample module={module} round={index + 1} "
                    "load_us=2.000 init_us=0.001 us=2.001 unit=μs "
                    "base=0xffff000010000000 entry=0xffff000010000abc "
                    "relocations=2 ready=1"
                )
        for module in self.modules:
            prefix = module.replace("-", "_")
            lines.extend(
                (
                    f"{prefix}_dynamic_load_median_us=2.000 μs",
                    f"{prefix}_dynamic_init_median_us=0.001 μs",
                    f"{prefix}_dynamic_load_to_ready_median_us=2.001 μs",
                )
            )
        lines.append("COMPONENT_DYNAMIC_LOAD_OK")
        return "\n".join(lines)

    def run_bench(self, arguments, *, log_text, status=0):
        self.args_file.unlink(missing_ok=True)
        self.stub_log.write_text(log_text, encoding="utf-8")
        env = {
            **os.environ,
            "PATH": f"{self.bin_dir}{os.pathsep}{os.environ['PATH']}",
            "STUB_ARGS_FILE": str(self.args_file),
            "STUB_LOG": str(self.stub_log),
            "STUB_STATUS": str(status),
        }
        return subprocess.run(
            ["bash", str(self.script), *arguments],
            cwd=self.workdir,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
        )

    def recorded_args(self):
        return self.args_file.read_text(encoding="utf-8").splitlines()

    def reported_log(self, text, mode="load"):
        match = re.search(
            rf"^[ ]*log     (target/arceos-component-bench/board\.{mode}\.[A-Za-z0-9]{{8}}\.log)$",
            text,
            re.MULTILINE,
        )
        self.assertIsNotNone(match, text)
        return match.group(1)

    def log_files(self):
        directory = self.workdir / "target" / "arceos-component-bench"
        if not directory.is_dir():
            return []
        return sorted(path.relative_to(self.workdir).as_posix() for path in directory.glob("board.*.log"))

    hidden_prefixes = (
        "component_bench ",
        "component_minus_inline_median_ns_per_call",
        "direct_minus_inline_median_ns_per_call",
        "extra_abstraction_median_ns_per_call",
        "component_dynamic_",
        "COMPONENT_BENCH_",
        "COMPONENT_DYNAMIC_",
        "component_load",
        "COMPONENT_LOAD_",
    )
    dynamic_median = re.compile(r"ax[_-][a-zA-Z0-9_-]+_dynamic_")

    def is_hidden(self, line):
        """Classify a line like run.sh: same prefixes, CR and surrounding space."""
        value = line.rstrip("\r")
        for prefix in ("[VM 1] ", "[test_output] "):
            value = value.removeprefix(prefix)
        value = value.strip()
        return (
            value.startswith(self.hidden_prefixes)
            or self.dynamic_median.match(value) is not None
        )

    def terminal_lines(self, log_text):
        return [line.rstrip("\r") for line in log_text.splitlines() if not self.is_hidden(line)]

    def test_load_streams_real_lines_and_prints_summary(self):
        log_text = self.valid_log()
        result = self.run_bench(["board", "load", "--extra", "value"], log_text=log_text)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.recorded_args(), [*self.target_args("load"), "--extra", "value"])
        log_path = self.reported_log(result.stdout)
        self.assertEqual(self.log_files(), [log_path])
        self.assertEqual((self.workdir / log_path).read_text(encoding="utf-8"), log_text)
        streamed = self.terminal_lines(log_text)
        self.assertEqual(
            streamed,
            [
                "[axbuild] cargo build package=arceos-component-bench ...",
                "Allocated board session: orangepi-5-plus slot=1",
                "U-Boot 2025.01 (Jan 01 2025 - 00:00:00 +0000)",
                "Booting kernel with command: dhcp image.fit && bootm",
                "Starting kernel ...",
                "[    0.000000] ArceOS boot: cpu 0 online",
            ],
        )
        lines = result.stdout.splitlines()
        self.assertEqual(lines[: len(streamed) + 1], [*streamed, ""])
        self.assertEqual(lines[len(streamed) + 1], "ArceOS  /  OrangePi 5 Plus  ·  1 CPU")
        for hidden in (
            "component_bench rounds=31",
            "component_dynamic_load module=",
            "component_dynamic_sample",
            "_dynamic_load_median_us",
            "COMPONENT_BENCH_OK",
            "COMPONENT_DYNAMIC_LOAD_OK",
        ):
            with self.subTest(hidden=hidden):
                self.assertNotIn(hidden, result.stdout)
        self.assertIn("ArceOS  /  OrangePi 5 Plus  ·  1 CPU\n", result.stdout)
        self.assertIn("PASS  5 components  ·  31 rounds  ·  155/155 samples\n", result.stdout)
        self.assertIn("Dynamic loading  ·  median (μs)\n", result.stdout)
        self.assertIn("ax-timer-list", result.stdout)
        self.assertNotIn("Call overhead", result.stdout)
        self.assertNotIn("Component - inline", result.stdout)

    def test_call_streams_real_lines_and_prints_summary(self):
        log_text = self.valid_log("call").replace(
            "COMPONENT_BENCH_OK", "[test_output] COMPONENT_BENCH_OK\r\n"
        )
        result = self.run_bench(["board", "call", "--extra", "a b"], log_text=log_text)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.recorded_args(), [*self.target_args("call"), "--extra", "a b"])
        log_path = self.reported_log(result.stdout, "call")
        self.assertEqual(self.log_files(), [log_path])
        self.assertEqual((self.workdir / log_path).read_bytes(), log_text.encode("utf-8"))
        streamed = self.terminal_lines(log_text)
        self.assertEqual(result.stdout.splitlines()[: len(streamed) + 1], [*streamed, ""])
        self.assertIn("PASS  3 call metrics\n", result.stdout)
        self.assertIn("Call overhead  ·  median (ns/call)\n", result.stdout)
        self.assertIn("Component - inline  4.902", result.stdout)
        for hidden in (
            "Dynamic loading", "155/155", "component_bench ", "COMPONENT_BENCH_OK",
            "_median_ns_per_call",
        ):
            self.assertNotIn(hidden, result.stdout)

    def test_terminal_hides_only_parser_protocol_records(self):
        diagnostics = [
            "note: component_dynamic_sample module=ax-io round=1 load_us=1.000 "
            "init_us=0.000 us=1.000 unit=μs base=0x1 entry=0x2 relocations=1 ready=1",
            "[VM 1] serial diagnostic mentioning component_bench rounds=31",
            "warning: COMPONENT_DYNAMIC_LOAD_OK not reached yet",
            "\x1b[32mstatus: board keep-alive\x1b[0m",
        ]
        log_lines = []
        for line in self.valid_log().splitlines():
            if line.startswith("component_dynamic_load module=ax-io "):
                line = f"[test_output] {line}\r"
            elif line.startswith("component_dynamic_sample module=ax-sched-rr round=1 "):
                line = f"[VM 1] {line}\r"
            elif line.startswith("component_dynamic_sample module=ax-cpumask round=31 "):
                line = f"  {line}  "
            elif line.startswith("ax_io_dynamic_load_to_ready_median_us="):
                line = f"[VM 1] [test_output] {line}\r"
            elif line == "COMPONENT_DYNAMIC_LOAD_OK":
                line = "  COMPONENT_DYNAMIC_LOAD_OK  "
            log_lines.append(line)
            if line.startswith("Allocated board session:"):
                log_lines.extend(diagnostics)
        log_text = "\n".join(log_lines) + "\n"
        result = self.run_bench(["board", "load"], log_text=log_text)
        self.assertEqual(result.returncode, 0, result.stderr)
        log_path = self.reported_log(result.stdout)
        self.assertEqual((self.workdir / log_path).read_bytes(), log_text.encode("utf-8"))
        self.assertGreaterEqual(len([line for line in log_lines if self.is_hidden(line)]), 155)
        visible = self.terminal_lines(log_text)
        self.assertEqual(result.stdout.splitlines()[: len(visible)], visible)
        for diagnostic in diagnostics:
            with self.subTest(diagnostic=diagnostic):
                self.assertIn(f"{diagnostic}\n", result.stdout)
        for hidden in (
            "component_dynamic_load module=",
            "component_dynamic_sample module=ax-sched-rr round=1",
            "component_dynamic_sample module=ax-cpumask round=31",
            "ax_io_dynamic_load_to_ready_median_us",
            "ax_sched_rr_dynamic_load_to_ready_median_us",
            "component_bench rounds=31 iterations_per_round",
            "COMPONENT_BENCH_OK",
        ):
            with self.subTest(hidden=hidden):
                self.assertNotIn(hidden, result.stdout)
        self.assertIn("PASS  5 components  ·  31 rounds  ·  155/155 samples\n", result.stdout)

    def test_load_streams_boot_lines_before_the_board_command_exits(self):
        self.assert_streams_boot_lines("load", "PASS  5 components  ·  31 rounds  ·  155/155 samples")

    def test_call_streams_boot_lines_before_the_board_command_exits(self):
        self.assert_streams_boot_lines("call", "PASS  3 call metrics")

    def assert_streams_boot_lines(self, mode, pass_line):
        log_lines = self.valid_log(mode).splitlines()
        head_count = 4
        boot_line = log_lines[head_count - 1]
        head_file = self.workdir / "head.log"
        tail_file = self.workdir / "tail.log"
        head_file.write_text("\n".join(log_lines[:head_count]) + "\n", encoding="utf-8")
        # head carries the separator LF, tail none, so head + tail == valid_log().
        tail_file.write_text("\n".join(log_lines[head_count:]), encoding="utf-8")
        ready = self.workdir / "boot-lines-sent"
        release = self.workdir / "release-board-command"
        cargo = self.bin_dir / "cargo"
        cargo.write_text(
            "#!/usr/bin/env bash\n"
            'printf \'%s\\n\' "$@" > "$STUB_ARGS_FILE"\n'
            'cat "$STUB_HEAD"\n'
            ': > "$STUB_READY"\n'
            "waited=0\n"
            'while [[ ! -e "$STUB_RELEASE" && $waited -lt 300 ]]; do\n'
            "    sleep 0.1\n"
            "    waited=$((waited + 1))\n"
            "done\n"
            'cat "$STUB_TAIL"\n'
            'exit "${STUB_STATUS:-0}"\n',
            encoding="utf-8",
        )
        cargo.chmod(0o755)
        env = {
            **os.environ,
            "PATH": f"{self.bin_dir}{os.pathsep}{os.environ['PATH']}",
            "STUB_ARGS_FILE": str(self.args_file),
            "STUB_HEAD": str(head_file),
            "STUB_TAIL": str(tail_file),
            "STUB_READY": str(ready),
            "STUB_RELEASE": str(release),
            "STUB_STATUS": "0",
        }
        process = subprocess.Popen(
            ["bash", str(self.script), "board", mode],
            cwd=self.workdir,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
        )
        stream = queue.Queue()

        def pump():
            for line in process.stdout:
                stream.put(line)
            stream.put(None)

        reader = threading.Thread(target=pump, daemon=True)
        reader.start()

        def cleanup():
            release.touch()
            if process.poll() is None:
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            reader.join(timeout=15)
            process.stdout.close()
            process.stderr.close()

        self.addCleanup(cleanup)
        seen = []
        deadline = time.monotonic() + 30.0
        try:
            while boot_line not in seen:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    self.fail(f"boot line not streamed in time; saw {seen!r}")
                try:
                    line = stream.get(timeout=remaining)
                except queue.Empty:
                    self.fail(f"boot line not streamed in time; saw {seen!r}")
                if line is None:
                    self.fail(f"script exited before streaming the boot line; saw {seen!r}")
                seen.append(line.rstrip("\r\n"))
            # The stub blocks after the boot line until the release file appears,
            # so seeing the line while the script is still running proves the
            # filter flushes each line instead of buffering until exit.
            self.assertIsNone(process.poll(), "the board command exited before release")
        finally:
            release.touch()
        try:
            while True:
                line = stream.get(timeout=30)
                if line is None:
                    break
                seen.append(line.rstrip("\r\n"))
        except queue.Empty:
            self.fail(f"script did not finish after release; saw {seen!r}")
        self.assertEqual(process.wait(timeout=30), 0)
        reader.join(timeout=15)
        self.assertEqual(process.stderr.read(), "")
        self.assertEqual(self.recorded_args(), self.target_args(mode))
        log_path = self.reported_log("\n".join(seen), mode)
        self.assertEqual(
            (self.workdir / log_path).read_text(encoding="utf-8"),
            self.valid_log(mode),
        )
        self.assertEqual(seen[:head_count], log_lines[:head_count])
        self.assertIn(pass_line, seen)
        self.assertFalse(any("component_dynamic_sample" in line for line in seen))
        self.assertFalse(any("_median_ns_per_call" in line for line in seen))

    def test_successive_runs_never_overwrite_previous_logs(self):
        first_log = self.valid_log()
        first = self.run_bench(["board", "load"], log_text=first_log)
        self.assertEqual(first.returncode, 0, first.stderr)
        first_path = self.reported_log(first.stdout)
        second_log = "\n".join(
            [
                "[axbuild] cargo build package=arceos-component-bench ...",
                "error: board session failed",
            ]
        )
        second = self.run_bench(["board", "call"], log_text=second_log, status=7)
        self.assertEqual(second.returncode, 7)
        second_path = self.reported_log(second.stderr, "call")
        self.assertNotEqual(first_path, second_path)
        self.assertEqual(self.log_files(), sorted([first_path, second_path]))
        self.assertEqual((self.workdir / first_path).read_text(encoding="utf-8"), first_log)
        self.assertEqual((self.workdir / second_path).read_text(encoding="utf-8"), second_log)
        third_log = self.valid_log()
        third = self.run_bench(["board", "load"], log_text=third_log)
        self.assertEqual(third.returncode, 0, third.stderr)
        third_path = self.reported_log(third.stdout)
        self.assertNotIn(third_path, (first_path, second_path))
        self.assertEqual(len(self.log_files()), 3)
        self.assertEqual((self.workdir / first_path).read_text(encoding="utf-8"), first_log)
        self.assertEqual((self.workdir / third_path).read_text(encoding="utf-8"), third_log)

    def test_raw_mode_streams_original_output_and_arguments(self):
        for mode in ("load", "call"):
            with self.subTest(mode=mode):
                log_text = self.valid_log(mode)
                result = self.run_bench(
                    ["board", mode, "--raw", "--target", "custom"], log_text=log_text, status=3
                )
                self.assertEqual(result.returncode, 3)
                self.assertEqual(result.stdout, log_text)
                self.assertEqual(self.recorded_args(), [*self.target_args(mode), "--target", "custom"])
                self.assertEqual(self.log_files(), [])

    def test_raw_flag_is_only_recognized_before_extra_arguments(self):
        result = self.run_bench(["board", "load", "--extra", "--raw"], log_text=self.valid_log())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.recorded_args(), [*self.target_args("load"), "--extra", "--raw"])
        self.assertIn("PASS  5 components", result.stdout)

    def test_wrong_or_missing_success_marker_and_mixed_log_fail(self):
        load = self.valid_log("load")
        call = self.valid_log("call")
        for mode, log_text in (
            ("load", call),
            ("call", load),
            ("load", load.replace("COMPONENT_DYNAMIC_LOAD_OK", "COMPONENT_BENCH_OK")),
            ("call", call.replace("COMPONENT_BENCH_OK", "COMPONENT_DYNAMIC_LOAD_OK")),
            ("load", load.removesuffix("COMPONENT_DYNAMIC_LOAD_OK")),
            ("call", call.removesuffix("COMPONENT_BENCH_OK")),
            ("load", f"{call}\n{load}"),
            ("call", f"{call}\n{load}"),
        ):
            with self.subTest(mode=mode, last_line=log_text.splitlines()[-1]):
                result = self.run_bench(["board", mode], log_text=log_text)
                self.assertEqual(result.returncode, 1)
                self.assertNotIn("PASS", result.stdout + result.stderr)
                self.assertIn("ArceOS component benchmark", result.stderr)
                log_path = self.reported_log(result.stderr, mode)
                self.assertEqual((self.workdir / log_path).read_bytes(), log_text.encode("utf-8"))

    def test_missing_samples_fails_without_pass(self):
        log_text = "\n".join(
            line for line in self.valid_log().splitlines() if not line.startswith("component_dynamic_sample")
        )
        result = self.run_bench(["board", "load"], log_text=log_text)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("PASS", result.stdout + result.stderr)
        self.assertIn("FAIL  board benchmark failed", result.stderr)
        self.assertIn("ArceOS component benchmark", result.stderr)
        log_path = self.reported_log(result.stderr)
        self.assertEqual((self.workdir / log_path).read_text(encoding="utf-8"), log_text)

    def test_command_failure_keeps_exit_code_and_shows_reason_and_tail(self):
        log_text = "\n".join(
            [
                "[axbuild] cargo build package=arceos-component-bench ...",
                "\x1b[31mserial line with color\x1b[0m",
                "error: could not compile `arceos-component-bench`",
            ]
        )
        result = self.run_bench(["board", "load"], log_text=log_text, status=101)
        self.assertEqual(result.returncode, 101)
        self.assertNotIn("PASS", result.stdout + result.stderr)
        self.assertIn("FAIL  board benchmark failed (exit status 101)", result.stderr)
        self.assertIn("  reason  error: could not compile `arceos-component-bench`", result.stderr)
        self.assertIn("    serial line with color\n", result.stderr)
        self.assertNotIn("\x1b", result.stderr)
        log_path = self.reported_log(result.stderr)
        self.assertEqual((self.workdir / log_path).read_text(encoding="utf-8"), log_text)

    def test_tee_failure_does_not_pass_even_when_log_is_complete(self):
        tee = self.bin_dir / "tee"
        tee.write_text(
            "#!/usr/bin/env bash\n"
            'target="${@: -1}"\n'
            'cat > "$target"\n'
            "exit 5\n",
            encoding="utf-8",
        )
        tee.chmod(0o755)
        log_text = self.valid_log()
        result = self.run_bench(["board", "load"], log_text=log_text)
        self.assertEqual(result.returncode, 5)
        self.assertNotIn("PASS", result.stdout + result.stderr)
        self.assertIn("FAIL  board benchmark failed (exit status 5)", result.stderr)
        self.assertIn("reason  tee failed while saving", result.stderr)
        log_path = self.reported_log(result.stderr)
        self.assertEqual((self.workdir / log_path).read_text(encoding="utf-8"), log_text)
        self.assertEqual(self.log_files(), [log_path])

    def test_missing_or_unknown_mode_does_not_run_cargo(self):
        for args in ([], ["both"], ["unknown", "--raw"], ["--raw"], ["--extra", "load"]):
            with self.subTest(args=args):
                result = self.run_bench(["board", *args], log_text="")
                self.assertEqual(result.returncode, 2)
                self.assertIn("usage:", result.stderr)
                self.assertFalse(self.args_file.exists())
                self.assertEqual(self.log_files(), [])

    def test_help_and_unsupported_target(self):
        usage = self.run_bench(["--help"], log_text="")
        self.assertEqual(usage.returncode, 0)
        self.assertIn("board load [--raw]", usage.stdout)
        self.assertIn("board call [--raw]", usage.stdout)
        self.assertIn("passed through to cargo xtask arceos board", usage.stdout)
        self.assertIn("target/arceos-component-bench/board.<mode>.XXXXXXXX.log", usage.stdout)
        self.assertIn("earlier logs are never overwritten", usage.stdout)
        for args in (["--help"], ["load", "--help"], ["call", "-h"]):
            board_help = self.run_bench(["board", *args], log_text="")
            self.assertEqual(board_help.returncode, 0)
            self.assertIn("--raw", board_help.stdout)
            self.assertFalse(self.args_file.exists())
        invalid = self.run_bench(["bogus"], log_text="")
        self.assertEqual(invalid.returncode, 2)
        self.assertIn("unsupported benchmark target: bogus", invalid.stderr)
        missing = self.run_bench([], log_text="")
        self.assertEqual(missing.returncode, 2)
        self.assertFalse(self.args_file.exists())


if __name__ == "__main__":
    unittest.main()
