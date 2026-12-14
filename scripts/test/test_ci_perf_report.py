#!/usr/bin/env python3

import importlib.util
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("ci_perf_report.py")
SPEC = importlib.util.spec_from_file_location("ci_perf_report", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_perf_report = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_perf_report)


class PerformanceReportTests(unittest.TestCase):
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
            "test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf",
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

    def test_performance_report_renders_virtio_net_benchmark_result(self):
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index=0 "
                "bits=67.109Mb elapsed=100ms throughput=671.089Mbps",
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index=1 "
                "bits=67.109Mb elapsed=100ms",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=tx index=0 "
                "bits=67.109Mb elapsed=120ms throughput=559.241Mbps",
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=rx "
                "avg=640Mbps samples=5 bits=67.109Mb rounds=5",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx "
                "avg=600Kbps samples=5 bits=67.109Mb rounds=5",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx "
                "avg=600Kbps",
            ]
        )
        report = ci_perf_report.render_report(
            "test-axvisor-self-hosted-board-orangepi-5-plus-virtio-net-peer-performance",
            "Board OrangePi 5 Plus · Inter-VM virtio-net performance",
            log_text,
        )

        self.assertIn("#### VirtIO-net inter-VM samples", report)
        self.assertIn(
            "| direction | index | bits | elapsed | throughput |", report
        )
        self.assertIn("| rx | 0 | 67.109Mb | 100ms | 671.089Mbps |", report)
        self.assertNotIn("| rx | 1 |", report)
        self.assertIn("| tx | 0 | 67.109Mb | 120ms | 559.241Mbps |", report)
        self.assertIn("#### VirtIO-net inter-VM result", report)
        self.assertIn(
            "| status | direction | avg | samples | rounds | bits |", report
        )
        self.assertIn("| PASS | rx | 640Mbps | 5 | 5 | 67.109Mb |", report)
        self.assertIn("| PASS | tx | 600Kbps | 5 | 5 | 67.109Mb |", report)
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {
                    "name": "virtio-net-peer/rx/throughput",
                    "unit": "Mbps",
                    "value": 640.0,
                },
                {
                    "name": "virtio-net-peer/tx/throughput",
                    "unit": "Mbps",
                    "value": 0.6,
                },
            ],
        )

    def test_performance_report_renders_iperf3_guest_results(self):
        log_text = "\n".join(
            [
                "AXVISOR_IPERF3_BEGIN direction=forward duration_seconds=60 streams=1",
                "Server output:",
                "[  5]   0.00-60.00   sec  1.00 GBytes   143 Mbits/sec  0 receiver",
                "AXVISOR_IPERF3_RESULT=PASS direction=forward status=0 "
                "duration_seconds=60 streams=1 throughput_gbps=0.14325 "
                "sender=VM2 receiver=VM1",
                "AXVISOR_IPERF3_RESULT=PASS direction=reverse status=0 "
                "duration_seconds=60 streams=1 throughput_mbps=495 "
                "sender=VM1 receiver=VM2",
                "AXVISOR_IPERF3_RESULT=FAIL direction=probe status=1 "
                "duration_seconds=60 streams=1 throughput_mbps=missing "
                "sender=VM2 receiver=VM1",
                "AXVISOR_IPERF3_SUMMARY=PASS mode=both duration_seconds=60 "
                "streams=1 forward_status=0 reverse_status=0",
            ]
        )
        report = ci_perf_report.render_report(
            "test-axvisor-self-hosted-board-orangepi-5-plus-virtio-net-peer-performance",
            "Board OrangePi 5 Plus · Inter-VM virtio-net performance",
            log_text,
        )

        self.assertIn("#### Linux iperf3 inter-VM result", report)
        self.assertIn(
            "| status | direction | duration_seconds | streams | throughput_gbps | sender | receiver |",
            report,
        )
        self.assertIn(
            "| PASS | forward | 60 | 1 | 0.14325 | VM2 | VM1 |",
            report,
        )
        self.assertIn(
            "| PASS | reverse | 60 | 1 | 0.495 | VM1 | VM2 |",
            report,
        )
        self.assertIn(
            "| FAIL | probe | 60 | 1 |  | VM2 | VM1 |",
            report,
        )
        self.assertEqual(
            ci_perf_report.render_benchmarks(log_text),
            [
                {
                    "name": "virtio-net-iperf3/forward/throughput",
                    "unit": "Gbps",
                    "value": 0.14325,
                },
                {
                    "name": "virtio-net-iperf3/reverse/throughput",
                    "unit": "Gbps",
                    "value": 0.495,
                },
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

if __name__ == "__main__":
    unittest.main()
