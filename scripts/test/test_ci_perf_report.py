#!/usr/bin/env python3

import importlib.util
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("ci_perf_report.py")
SPEC = importlib.util.spec_from_file_location("ci_perf_report", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
ci_perf_report = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci_perf_report)


MATRIX_PAIR_SPECS = (
    (
        "linux-linux",
        "linux-client",
        "linux-server",
        "esnet-3.19.1",
        0.5,
        0.4,
        60.0,
        59.5,
    ),
    (
        "starryos-starryos",
        "starryos-client",
        "starryos-server",
        "esnet-3.19.1",
        0.8,
        0.75,
        60.25,
        59.0,
    ),
    (
        "arceos-arceos",
        "arceos-client",
        "arceos-server",
        "arceos-compat-v1",
        0.625,
        0.6,
        60.0,
        61.0,
    ),
    (
        "linux-starryos",
        "linux-client",
        "starryos-server",
        "esnet-3.19.1",
        0.4,
        0.8,
        59.0,
        60.5,
    ),
)


def iperf3_result_line(
    pair: str,
    direction: str,
    sender: str,
    receiver: str,
    implementation: str,
    *,
    gbps: float,
    elapsed: float,
) -> str:
    receiver_bytes = int(round(gbps * elapsed * 1_000_000_000 / 8.0))
    if implementation == "arceos-compat-v1":
        head = (
            f"AXVISOR_IPERF3_RESULT=PASS direction={direction} "
            "status=0 duration_seconds=60 streams=1 "
            f"throughput_gbps={gbps:.6f} sender={sender} receiver={receiver} "
            f"pair={pair}"
        )
    else:
        head = (
            f"AXVISOR_IPERF3_RESULT=PASS pair={pair} direction={direction} "
            "status=0 duration_seconds=60 streams=1 "
            f"throughput_gbps={gbps:.6f} sender={sender} receiver={receiver}"
        )
    return (
        f"{head} implementation={implementation} receiver_bytes={receiver_bytes} "
        f"elapsed_seconds={elapsed:.6f}"
    )


def strict_matrix_log(
    *,
    set_nominal: str = "1800000000",
    status_nominal: str | None = None,
    include_status: bool = True,
    warning: str | None = None,
    pairs: tuple[
        tuple[str, str, str, str, float, float, float, float], ...
    ] = MATRIX_PAIR_SPECS,
    end_marker: str = "END",
) -> str:
    status_nominal = status_nominal or set_nominal
    lines = []
    if warning is not None:
        lines.append(warning)
    lines.append(
        "axvisor:/$ echo AXVISOR_CPUFREQ_SET=PASS domains=1,2 nominal_hz=1700000000"
    )
    lines.append(
        "axvisor:/$ echo cpufreq: domain 1 policy update failed: echoed,not-an-event"
    )
    lines.extend(
        [
            f"AXVISOR_CPUFREQ_FIXED domain=1 nominal_hz={set_nominal} "
            f"readback_hz={set_nominal} readback_source=runtime-current-opp",
            f"AXVISOR_CPUFREQ_FIXED domain=2 nominal_hz={set_nominal} "
            f"readback_hz={set_nominal} readback_source=runtime-current-opp",
            f"AXVISOR_CPUFREQ_SET=PASS domains=1,2 nominal_hz={set_nominal}",
            "[VM 2] axvisor:/$ echo AXVISOR_IPERF3_RESULT=PASS pair=linux-linux "
            "direction=forward status=0 duration_seconds=60 streams=1 "
            "throughput_gbps=9.999 sender=linux-client receiver=linux-server",
        ]
    )
    for (
        pair,
        client,
        server,
        implementation,
        forward,
        reverse,
        forward_elapsed,
        reverse_elapsed,
    ) in pairs:
        lines.append(
            iperf3_result_line(
                pair,
                "forward",
                client,
                server,
                implementation,
                gbps=forward,
                elapsed=forward_elapsed,
            )
        )
        lines.append(
            iperf3_result_line(
                pair,
                "reverse",
                server,
                client,
                implementation,
                gbps=reverse,
                elapsed=reverse_elapsed,
            )
        )
        if implementation == "arceos-compat-v1":
            lines.append(
                f"AXVISOR_IPERF3_SUMMARY=PASS mode=both duration_seconds=60 "
                f"streams=1 forward_status=0 reverse_status=0 pair={pair}"
            )
        else:
            lines.append(
                f"AXVISOR_IPERF3_SUMMARY=PASS pair={pair} mode=both "
                "duration_seconds=60 streams=1 forward_status=0 reverse_status=0"
            )
    if include_status:
        for domain in ("1", "2"):
            lines.append(
                f"AXVISOR_CPUFREQ_STATUS domain={domain} nominal_hz={status_nominal} "
                f"readback_hz={status_nominal} readback_source=runtime-current-opp "
                "match=true"
            )
        lines.append(
            f"AXVISOR_CPUFREQ_STATUS=PASS domains=1,2 nominal_hz={status_nominal}"
        )
    pair_names = ",".join(str(spec[0]) for spec in pairs)
    lines.append(
        f"axvisor:/$ echo AXVISOR_IPERF3_MATRIX={end_marker} pairs={pair_names}"
    )
    lines.append(f"AXVISOR_IPERF3_MATRIX={end_marker} pairs={pair_names}")
    return "\n".join(lines)


def strict_requirements(
    *, expected_pairs: int = 4, pair_order: tuple[str, ...] | None = None
) -> ci_perf_report.Iperf3MatrixRequirements:
    return ci_perf_report.Iperf3MatrixRequirements(
        expected_pairs=expected_pairs,
        expected_pair_order=(
            pair_order
            if pair_order is not None
            else tuple(str(spec[0]) for spec in MATRIX_PAIR_SPECS)
        ),
        expected_duration_seconds=60,
        duration_tolerance_seconds=1.0,
        expected_streams=1,
        expected_cpufreq_hz=1_800_000_000,
        expected_cpufreq_domains=("1", "2"),
    )


def mutate_line(log_text: str, prefix: str, transform) -> str:
    lines = log_text.splitlines()
    matches = [index for index, line in enumerate(lines) if line.startswith(prefix)]
    if len(matches) != 1:
        raise AssertionError(
            f"expected one line starting with {prefix!r}, found {len(matches)}"
        )
    lines[matches[0]] = transform(lines[matches[0]])
    return "\n".join(lines)


def remove_line(log_text: str, prefix: str) -> str:
    lines = log_text.splitlines()
    remaining = [line for line in lines if not line.startswith(prefix)]
    if len(remaining) != len(lines) - 1:
        raise AssertionError(
            f"expected one line starting with {prefix!r} to remove"
        )
    return "\n".join(remaining)


def duplicate_line(log_text: str, prefix: str) -> str:
    lines = log_text.splitlines()
    matches = [index for index, line in enumerate(lines) if line.startswith(prefix)]
    if len(matches) != 1:
        raise AssertionError(
            f"expected one line starting with {prefix!r}, found {len(matches)}"
        )
    lines.insert(matches[0] + 1, lines[matches[0]])
    return "\n".join(lines)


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

    def test_legacy_virtio_net_report_normalizes_mixed_units_to_gbps(self):
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index=0 "
                "bits=67.109Mb elapsed=100ms throughput=671.089Mbps",
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index=1 "
                "bits=67.109Mb elapsed=100ms",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=tx index=0 "
                "bits=67.109Mb elapsed=120ms throughput=0.559241Gbps",
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=rx "
                "avg=640Mbps samples=5 bits=67.109Mb rounds=5",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx "
                "avg=0.6Gbps samples=5 bits=67.109Mb rounds=5",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx "
                "avg=0.6Gbps",
            ]
        )
        report = ci_perf_report.render_report(
            "test-axvisor-self-hosted-board-orangepi-5-plus-virtio-net-peer-performance",
            "Board OrangePi 5 Plus · Inter-VM virtio-net performance",
            log_text,
        )

        self.assertIn("#### ArceOS/ArceOS legacy TX/RX samples (Gbps)", report)
        self.assertIn(
            "| direction | index | bits | elapsed | throughput_gbps |", report
        )
        self.assertIn("| rx | 0 | 67.109Mb | 100ms | 0.671089 |", report)
        self.assertNotIn("| rx | 1 |", report)
        self.assertIn("| tx | 0 | 67.109Mb | 120ms | 0.559241 |", report)
        self.assertIn("#### ArceOS/ArceOS legacy TX/RX result (Gbps)", report)
        self.assertIn(
            "| status | direction | avg_gbps | samples | rounds | bits |", report
        )
        self.assertIn("| PASS | rx | 0.64 | 5 | 5 | 67.109Mb |", report)
        self.assertIn("| PASS | tx | 0.6 | 5 | 5 | 67.109Mb |", report)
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
                    "unit": "Gbps",
                    "value": 0.6,
                },
            ],
        )

    def test_historical_legacy_virtio_net_metrics_keep_mbps_unit(self):
        log_text = "\n".join(
            [
                "[VM 1] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=rx "
                "avg=640Mbps samples=5 bits=67.109Mb rounds=5",
                "[VM 2] AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx "
                "avg=600Kbps samples=5 bits=67.109Mb rounds=5",
            ]
        )

        report = ci_perf_report.render_report("board", "Historical", log_text)

        self.assertIn("| PASS | rx | 0.64 | 5 | 5 | 67.109Mb |", report)
        self.assertIn("| PASS | tx | 0.0006 | 5 | 5 | 67.109Mb |", report)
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
                "sender=client-a receiver=server-b",
                "AXVISOR_IPERF3_RESULT=PASS direction=reverse status=0 "
                "duration_seconds=60 streams=1 throughput_mbps=495 "
                "sender=server-b receiver=client-a",
                "AXVISOR_IPERF3_RESULT=FAIL direction=probe status=1 "
                "duration_seconds=60 streams=1 throughput_mbps=missing "
                "sender=client-a receiver=server-b",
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
        self.assertNotIn("ESnet iperf3 3.19.1", report)
        self.assertIn(
            "| status | pair | direction | duration_seconds | streams | throughput_gbps | sender | receiver |",
            report,
        )
        self.assertIn(
            "| PASS | linux-linux | forward | 60 | 1 | 0.14325 | client-a | server-b |",
            report,
        )
        self.assertIn(
            "| PASS | linux-linux | reverse | 60 | 1 | 0.495 | server-b | client-a |",
            report,
        )
        self.assertIn(
            "| FAIL | linux-linux | probe | 60 | 1 |  | client-a | server-b |",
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

    def test_historical_iperf3_guest_pairs_keep_six_distinct_measurements(self):
        lines = []
        expected = []
        pairs = (
            ("linux-linux", "0.111", "0.112", ""),
            ("arceos-arceos", "0.221", "0.222", "arceos-arceos/"),
            ("arceos-linux", "0.331", "0.332", "arceos-linux/"),
        )
        for pair, forward, reverse, metric_pair_path in pairs:
            for direction, throughput in (("forward", forward), ("reverse", reverse)):
                lines.append(
                    f"AXVISOR_IPERF3_RESULT=PASS direction={direction} pair={pair} "
                    f"status=0 duration_seconds=60 streams=1 "
                    f"throughput_gbps={throughput} sender=peer-a receiver=peer-b"
                )
                expected.append(
                    {
                        "name": (
                            f"virtio-net-iperf3/{metric_pair_path}"
                            f"{direction}/throughput"
                        ),
                        "unit": "Gbps",
                        "value": float(throughput),
                    }
                )

        log_text = "\n".join(lines)
        report = ci_perf_report.render_report("board", "Three guest pairs", log_text)

        self.assertIn("#### iperf3 inter-VM result by guest pair", report)
        self.assertNotIn("ESnet iperf3 3.19.1", report)
        for pair in ("linux-linux", "arceos-arceos", "arceos-linux"):
            self.assertEqual(report.count(f"| PASS | {pair} |"), 2)
        self.assertIn("| PASS | arceos-arceos | forward |", report)
        self.assertIn("| PASS | arceos-linux | reverse |", report)
        self.assertEqual(ci_perf_report.render_benchmarks(log_text), expected)

    def test_four_pair_strict_report_prints_one_compact_table(self):
        log_text = "  board_id: orangepi-01\n" + strict_matrix_log()
        requirements = strict_requirements()
        report = ci_perf_report.render_report(
            "board",
            "Mixed matrix",
            log_text,
            compact_iperf3_matrix=True,
            iperf3_requirements=requirements,
        )

        self.assertNotIn("#### iperf3 inter-VM result by guest pair", report)
        self.assertIn("#### virtio-net iperf3 接收端吞吐量（Gbps）", report)
        self.assertIn("board_id: `orangepi-01`", report)
        self.assertNotIn("#### ArceOS/ArceOS legacy TX/RX result (Gbps)", report)
        self.assertIn(
            "| 组合 | 客户端 | 服务端 | 实现 | A76 nominal Hz | "
            "正向接收端 Gbps | 反向接收端 Gbps |",
            report,
        )
        for pair, _client, _server, _implementation, *_values in MATRIX_PAIR_SPECS:
            self.assertEqual(report.count(f"| {pair} |"), 1)
        self.assertIn(
            "| linux-linux | linux-client | linux-server | esnet-3.19.1 | "
            "1800000000 | 0.500000 | 0.400000 |",
            report,
        )
        self.assertIn(
            "| arceos-arceos | arceos-client | arceos-server | arceos-compat-v1 | "
            "1800000000 | 0.625000 | 0.600000 |",
            report,
        )
        self.assertNotIn("9.999", report)
        self.assertEqual(
            len(
                ci_perf_report.require_complete_iperf3_matrix(
                    log_text, 4, requirements=requirements
                )
            ),
            4,
        )
        expected = []
        for pair, _client, _server, _implementation, forward, reverse, *_rest in MATRIX_PAIR_SPECS:
            pair_path = "" if pair == ci_perf_report.IPERF3_DEFAULT_PAIR else f"{pair}/"
            for direction, value in (("forward", forward), ("reverse", reverse)):
                expected.append(
                    {
                        "name": (
                            f"virtio-net-iperf3/{pair_path}"
                            f"{direction}/throughput"
                        ),
                        "unit": "Gbps",
                        "value": value,
                        "verified": True,
                    }
                )
        self.assertEqual(
            ci_perf_report.render_benchmarks(
                log_text, iperf3_requirements=requirements
            ),
            expected,
        )

    def test_strict_matrix_replays_confirmed_a76_nominal(self):
        log_text = strict_matrix_log(pairs=MATRIX_PAIR_SPECS[:1])
        requirements = strict_requirements(
            expected_pairs=1, pair_order=("linux-linux",)
        )
        report = ci_perf_report.render_report(
            "board",
            "Mixed matrix",
            log_text,
            compact_iperf3_matrix=True,
            iperf3_requirements=requirements,
        )

        self.assertIn(
            "| 组合 | 客户端 | 服务端 | 实现 | A76 nominal Hz | "
            "正向接收端 Gbps | 反向接收端 Gbps |",
            report,
        )
        self.assertIn(
            "| linux-linux | linux-client | linux-server | esnet-3.19.1 | "
            "1800000000 | 0.500000 | 0.400000 |",
            report,
        )
        self.assertIn("`readback` 不是 PMU 实测频率", report)
        self.assertIn("`receiver_bytes × 8 ÷ elapsed_seconds ÷ 10^9`", report)
        self.assertEqual(
            len(
                ci_perf_report.require_complete_iperf3_matrix(
                    log_text, 1, requirements=requirements
                )
            ),
            1,
        )

    def test_strict_matrix_rejects_unconfirmed_a76_nominal(self):
        requirements = strict_requirements(
            expected_pairs=1, pair_order=("linux-linux",)
        )
        cases = (
            strict_matrix_log(
                include_status=False, pairs=MATRIX_PAIR_SPECS[:1]
            ),
            strict_matrix_log(
                status_nominal="1700000000", pairs=MATRIX_PAIR_SPECS[:1]
            ),
            strict_matrix_log(
                set_nominal="1700000000",
                status_nominal="1700000000",
                pairs=MATRIX_PAIR_SPECS[:1],
            ),
            strict_matrix_log(
                warning="cpufreq: domain 1 policy update failed: synthetic",
                pairs=MATRIX_PAIR_SPECS[:1],
            ),
            strict_matrix_log(
                warning="cpufreq: hardware limit refresh failed: synthetic",
                pairs=MATRIX_PAIR_SPECS[:1],
            ),
            strict_matrix_log(
                warning="cpufreq: domain 1 fixed request 1800000000 Hz "
                "constrained to 1700000000 Hz by maximum frequency limit",
                pairs=MATRIX_PAIR_SPECS[:1],
            ),
        )
        for log_text in cases:
            rows, problems = ci_perf_report.iperf3_matrix_rows(
                log_text, requirements
            )
            self.assertEqual(rows, [])
            self.assertTrue(
                any("A76 cpufreq" in problem for problem in problems), problems
            )
            self.assertIsNone(
                ci_perf_report.iperf3_matrix_table(log_text, requirements)
            )
            with self.assertRaisesRegex(ValueError, "A76 cpufreq"):
                ci_perf_report.require_complete_iperf3_matrix(
                    log_text, 1, requirements=requirements
                )
            self.assertEqual(
                ci_perf_report.render_benchmarks(
                    log_text, iperf3_requirements=requirements
                ),
                [],
            )

    def test_iperf3_matrix_omits_incomplete_or_duplicate_directions(self):
        requirements = strict_requirements(
            expected_pairs=1, pair_order=("linux-linux",)
        )
        duplicate_forward = duplicate_line(
            strict_matrix_log(pairs=MATRIX_PAIR_SPECS[:1]),
            "AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=forward",
        )

        rows, problems = ci_perf_report.iperf3_matrix_rows(
            duplicate_forward, requirements
        )

        self.assertEqual(rows, [])
        self.assertTrue(any("2 forward results" in problem for problem in problems))
        report = ci_perf_report.render_report(
            "board",
            "Incomplete",
            duplicate_forward,
            iperf3_requirements=requirements,
        )
        self.assertNotIn(
            "#### virtio-net iperf3 接收端吞吐量（Gbps）",
            report,
        )
        self.assertIn("无法复核", report)
        with self.assertRaisesRegex(ValueError, "2 forward results"):
            ci_perf_report.require_complete_iperf3_matrix(
                duplicate_forward, 1, requirements=requirements
            )
        self.assertEqual(
            ci_perf_report.render_benchmarks(
                duplicate_forward, iperf3_requirements=requirements
            ),
            [],
        )

        missing_reverse = remove_line(
            strict_matrix_log(pairs=MATRIX_PAIR_SPECS[:1]),
            "AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=reverse",
        )
        rows, problems = ci_perf_report.iperf3_matrix_rows(
            missing_reverse, requirements
        )
        self.assertEqual(rows, [])
        self.assertTrue(any("0 reverse results" in problem for problem in problems))

    def test_iperf3_matrix_checks_marker_and_exit_status_independently(self):
        requirements = strict_requirements(
            expected_pairs=1, pair_order=("linux-linux",)
        )
        base = strict_matrix_log(pairs=MATRIX_PAIR_SPECS[:1])
        for marker, exit_status in (("FAIL", "0"), ("PASS", "1")):
            log_text = base
            for direction in ("forward", "reverse"):
                log_text = mutate_line(
                    log_text,
                    f"AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction={direction}",
                    lambda line: line.replace(
                        "AXVISOR_IPERF3_RESULT=PASS",
                        f"AXVISOR_IPERF3_RESULT={marker}",
                        1,
                    ).replace(
                        "status=0",
                        f"status={exit_status}",
                        1,
                    ),
                )
            rows, problems = ci_perf_report.iperf3_matrix_rows(
                log_text, requirements
            )

            self.assertEqual(rows, [])
            if marker == "FAIL":
                self.assertTrue(any("marker status is FAIL" in problem for problem in problems))
            else:
                self.assertTrue(any("exit status is 1" in problem for problem in problems))

    def test_legacy_iperf3_matrix_is_readable_but_unverified(self):
        log_text = "\n".join(
            [
                "AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=forward "
                "status=0 duration_seconds=60 streams=1 throughput_gbps=0.5 "
                "sender=linux-client receiver=linux-server",
                "AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=reverse "
                "status=0 duration_seconds=60 streams=1 throughput_gbps=0.4 "
                "sender=linux-server receiver=linux-client",
                "AXVISOR_IPERF3_MATRIX=PASS pairs=linux-linux",
            ]
        )

        report = ci_perf_report.render_report("board", "Legacy matrix", log_text)
        compact = ci_perf_report.render_report(
            "board",
            "Legacy matrix",
            log_text,
            compact_iperf3_matrix=True,
        )

        self.assertIn("#### Linux iperf3 inter-VM result（无法复核）", report)
        self.assertIn("状态：无法复核", report)
        self.assertIn(
            "| PASS | linux-linux | forward | 60 | 1 | 0.5 |", report
        )
        self.assertNotIn("#### virtio-net iperf3 接收端吞吐量（Gbps）", report)
        self.assertIn("状态：无法复核", compact)
        self.assertNotIn("#### virtio-net iperf3 接收端吞吐量（Gbps）", compact)
        self.assertEqual(ci_perf_report.render_benchmarks(log_text), [])

        rows, problems = ci_perf_report.iperf3_matrix_rows(log_text)
        self.assertEqual(rows, [])
        self.assertTrue(
            any("legacy matrix marker" in problem for problem in problems), problems
        )
        self.assertIsNone(ci_perf_report.iperf3_matrix_table(log_text))
        with self.assertRaisesRegex(ValueError, "legacy matrix marker"):
            ci_perf_report.require_complete_iperf3_matrix(log_text, 1)

    def test_iperf3_matrix_rejects_contract_violations(self):
        requirements = strict_requirements()
        base = strict_matrix_log()
        forward_prefix = (
            "AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=forward"
        )
        reverse_prefix = (
            "AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=reverse"
        )
        cases = [
            (
                "expected pairs",
                strict_matrix_log(pairs=MATRIX_PAIR_SPECS[:1]),
                "expected 4 pairs",
            ),
            (
                "duplicate direction",
                duplicate_line(base, forward_prefix),
                "2 forward results",
            ),
            (
                "endpoint roles",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        "sender=linux-client receiver=linux-server",
                        "sender=linux-server receiver=linux-client",
                    ),
                ),
                "roles are inconsistent",
            ),
            (
                "requested duration",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        "duration_seconds=60", "duration_seconds=1", 1
                    ),
                ),
                "duration_seconds",
            ),
            (
                "elapsed duration",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        "elapsed_seconds=60.000000",
                        "elapsed_seconds=61.500000",
                        1,
                    ),
                ),
                "elapsed_seconds",
            ),
            (
                "stream count",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace("streams=1", "streams=8", 1),
                ),
                "streams",
            ),
            (
                "receiver bytes",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        "receiver_bytes=3750000000",
                        "receiver_bytes=0",
                        1,
                    ),
                ),
                "receiver_bytes",
            ),
            (
                "throughput recomputation",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        "throughput_gbps=0.500000",
                        "throughput_gbps=9.999000",
                        1,
                    ),
                ),
                "disagrees with receiver_bytes/elapsed_seconds",
            ),
            (
                "throughput rounding error",
                mutate_line(
                    base,
                    "AXVISOR_IPERF3_RESULT=PASS direction=forward",
                    lambda line: line.replace(
                        "throughput_gbps=0.625000",
                        "throughput_gbps=0.63",
                        1,
                    ),
                ),
                "disagrees with receiver_bytes/elapsed_seconds",
            ),
            (
                "missing summary",
                remove_line(
                    base, "AXVISOR_IPERF3_SUMMARY=PASS pair=linux-linux"
                ),
                "0 summaries",
            ),
            (
                "summary duration",
                mutate_line(
                    base,
                    "AXVISOR_IPERF3_SUMMARY=PASS pair=linux-linux",
                    lambda line: line.replace(
                        "duration_seconds=60", "duration_seconds=59", 1
                    ),
                ),
                "summary duration_seconds",
            ),
            (
                "missing final marker",
                remove_line(base, "AXVISOR_IPERF3_MATRIX=END"),
                "expected one final matrix END marker, found 0",
            ),
            (
                "duplicate final marker",
                duplicate_line(base, "AXVISOR_IPERF3_MATRIX=END"),
                "expected one final matrix END marker, found 2",
            ),
            (
                "duplicate round cpufreq set",
                duplicate_line(base, "AXVISOR_CPUFREQ_SET=PASS"),
                "set events are incomplete or duplicated",
            ),
            (
                "incomplete fixed frequency before",
                remove_line(base, "AXVISOR_CPUFREQ_FIXED domain=2"),
                "fixed events are incomplete or duplicated",
            ),
            (
                "incomplete fixed frequency after",
                remove_line(base, "AXVISOR_CPUFREQ_STATUS domain=2"),
                "status_readback events are incomplete or duplicated",
            ),
            (
                "pair order",
                mutate_line(
                    base,
                    "AXVISOR_IPERF3_MATRIX=END",
                    lambda line: line.replace(
                        "linux-linux,starryos-starryos",
                        "starryos-starryos,linux-linux",
                    ),
                ),
                "expected pair order",
            ),
            (
                "implementation disagreement",
                mutate_line(
                    base,
                    reverse_prefix,
                    lambda line: line.replace(
                        "implementation=esnet-3.19.1",
                        "implementation=arceos-compat-v1",
                        1,
                    ),
                ),
                "implementation disagree",
            ),
            (
                "unknown implementation",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        "implementation=esnet-3.19.1",
                        "implementation=other",
                        1,
                    ),
                ),
                "unrecognized implementation",
            ),
            (
                "missing implementation",
                mutate_line(
                    base,
                    forward_prefix,
                    lambda line: line.replace(
                        " implementation=esnet-3.19.1", "", 1
                    ),
                ),
                "missing implementation",
            ),
        ]

        for name, log_text, expected_problem in cases:
            with self.subTest(case=name):
                rows, problems = ci_perf_report.iperf3_matrix_rows(
                    log_text, requirements
                )
                self.assertEqual(rows, [])
                self.assertTrue(
                    any(expected_problem in problem for problem in problems),
                    problems,
                )
                self.assertIsNone(
                    ci_perf_report.iperf3_matrix_table(log_text, requirements)
                )
                with self.assertRaises(ValueError) as raised:
                    ci_perf_report.require_complete_iperf3_matrix(
                        log_text, 4, requirements=requirements
                    )
                self.assertIn(expected_problem, str(raised.exception))
                report = ci_perf_report.render_report(
                    "board",
                    "Invalid matrix",
                    log_text,
                    iperf3_requirements=requirements,
                )
                self.assertNotIn(
                    "#### virtio-net iperf3 接收端吞吐量（Gbps）", report
                )
                self.assertIn("无法复核", report)
                self.assertEqual(
                    ci_perf_report.render_benchmarks(
                        log_text, iperf3_requirements=requirements
                    ),
                    [],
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
