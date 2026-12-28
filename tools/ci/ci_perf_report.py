#!/usr/bin/env python3

import argparse
import json
import math
import re
import sys
from pathlib import Path
from typing import NamedTuple


VCPU_SAMPLE_PATTERN = re.compile(r"VCPU_PERF_SAMPLE\s+(?P<fields>.+)")
VCPU_RESULT_PATTERN = re.compile(r"VCPU_PERF_RESULT\s+(?P<fields>.+)")
TASK_SWITCH_PATTERN = re.compile(r"AXVISOR_TASK_SWITCH_GROUP_SUMMARY\s+(?P<fields>.+)")
IVSHMEM_ROUNDTRIP_MARKER = "AXVISOR_IVSHMEM_BENCH_MODE=roundtrip"
IVSHMEM_RESULT_PATTERN = re.compile(r"AXVISOR_IVSHMEM_BENCH_RESULT=(?P<status>\S+)\s*(?P<fields>.*)")
IVSHMEM_CASE_PATTERN = re.compile(
    r"average\s+sendBandwidth\s*=\s*(?P<send>[\d.]+)\s*MB/s\s*,\s*"
    r"average\s+receiveBandwidth\s*=\s*(?P<receive>[\d.]+)\s*MB/s\s*,\s*"
    r"testTime\s*=\s*(?P<test_time>\d+)\s*,\s*"
    r"datasize\s*=\s*(?P<datasize>\d+)"
)

# A statistics line is either the current microsecond form (six `*_us` fields,
# each with exactly three decimals) or the legacy nanosecond form (six `*_ns`
# integers). The alternation also keeps one line from mixing the two: a row that
# names some statistics in `_us` and others in `_ns` matches neither branch and
# is dropped instead of being read under a guessed unit.
IVSHMEM_LATENCY_PATTERN = re.compile(
    # `strip_line_prefixes` removes the leading `[test_output] ` marker, so the
    # marker only has to be optional here.
    r"(?:\[test_output\]\s+)?latency\s+roundtrip\s+"
    r"frame_bytes\s*=\s*(?P<frame_bytes>\d+)\s+"
    r"iterations\s*=\s*(?P<iterations>\d+)\s+"
    r"warmup\s*=\s*(?P<warmup>\d+)\s+"
    r"(?:"
    r"min_us\s*=\s*(?P<min_us>\d+\.\d{3})\s+"
    r"avg_us\s*=\s*(?P<avg_us>\d+\.\d{3})\s+"
    r"p50_us\s*=\s*(?P<p50_us>\d+\.\d{3})\s+"
    r"p95_us\s*=\s*(?P<p95_us>\d+\.\d{3})\s+"
    r"p99_us\s*=\s*(?P<p99_us>\d+\.\d{3})\s+"
    r"max_us\s*=\s*(?P<max_us>\d+\.\d{3})"
    r"|"
    r"min_ns\s*=\s*(?P<min_ns>\d+)\s+"
    r"avg_ns\s*=\s*(?P<avg_ns>\d+)\s+"
    r"p50_ns\s*=\s*(?P<p50_ns>\d+)\s+"
    r"p95_ns\s*=\s*(?P<p95_ns>\d+)\s+"
    r"p99_ns\s*=\s*(?P<p99_ns>\d+)\s+"
    r"max_ns\s*=\s*(?P<max_ns>\d+)"
    r")"
    # The trailing notification mode is optional: historical logs without it
    # still parse, and parse_log marks them unknown instead of guessing poll.
    r"(?:\s+notify\s*=\s*(?P<notify>\S+))?\s*$"
)
IVSHMEM_LATENCY_STATISTICS = ("min", "avg", "p50", "p95", "p99", "max")
IVSHMEM_LATENCY_ORDERED = ("min", "p50", "p95", "p99", "max")
IVSHMEM_LATENCY_FIELDS = {
    "us": tuple(f"{name}_us" for name in IVSHMEM_LATENCY_STATISTICS),
    "ns": tuple(f"{name}_ns" for name in IVSHMEM_LATENCY_STATISTICS),
}
IVSHMEM_LATENCY_FRAME_BYTES = 48
IVSHMEM_LATENCY_UNKNOWN_NOTIFY = "unknown"
# `unknown` marks historical rows that predate the notify token. Doorbell and
# unknown rows stay visible in report details but never enter the formal poll
# series.
IVSHMEM_LATENCY_NOTIFY_MODES = (
    "poll",
    "doorbell",
    IVSHMEM_LATENCY_UNKNOWN_NOTIFY,
)
IVSHMEM_LATENCY_PUBLISHED_NOTIFY = "poll"
IVSHMEM_LATENCY_FORMAL_CHECK_PREFIX = "test-axvisor-self-hosted-board-"
IVSHMEM_LATENCY_FORMAL_CHECK_SUFFIXES = ("-ivshmem", "-ivshmem-latency")
IVSHMEM_LATENCY_PUBLISH_STATUS_FIELD = "publish_status"


def ivshmem_latency_row_unit(row: dict[str, str]) -> str | None:
    """Return the unit a statistics row was written in, or None when unclear.

    A row carries either the six `*_us` fields or the six `*_ns` fields; a row
    with only part of one set, or a mix of the two, has no single unit.
    """
    for unit, names in IVSHMEM_LATENCY_FIELDS.items():
        if all(row.get(name) is not None for name in names):
            return unit
    return None


def ivshmem_latency_nanoseconds(row: dict[str, str], unit: str) -> dict[str, int] | None:
    """Convert one statistics row to integer nanoseconds.

    The microsecond form keeps the nanosecond remainder as three decimals, so
    scaling by 1000 restores the exact integer the program measured; comparing
    those integers keeps the ordering checks free of floating point error.
    """
    values: dict[str, int] = {}
    for name in IVSHMEM_LATENCY_STATISTICS:
        text = row.get(f"{name}_{unit}")
        if text is None:
            return None
        if unit == "us":
            whole, _, fraction = text.partition(".")
            if len(fraction) != 3 or not whole.isascii() or not fraction.isascii():
                return None
            if not whole.isdigit() or not fraction.isdigit():
                return None
            values[name] = int(whole) * 1000 + int(fraction)
        else:
            if not text.isascii() or not text.isdigit():
                return None
            values[name] = int(text)
    return values


class IvshmemLatencySample(NamedTuple):
    iterations: int
    warmup: int
    values_ns: dict[str, int]


def ivshmem_latency_sample(row: dict[str, str]) -> IvshmemLatencySample | None:
    """Reject a latency sample that cannot describe a real measurement.

    The app publishes one probe size and positive monotonic percentiles; a
    sample with a different frame size, a non-positive iteration/avg/min value
    or out-of-order percentiles is a corrupted log line and must not become a
    metric. Both the microsecond and the legacy nanosecond form are checked on
    the same integer nanosecond scale.
    """
    if row.get("frame_bytes") != str(IVSHMEM_LATENCY_FRAME_BYTES):
        return None
    notify = row.get("notify")
    if notify not in IVSHMEM_LATENCY_NOTIFY_MODES:
        return None
    unit = ivshmem_latency_row_unit(row)
    if unit is None:
        return None
    values = ivshmem_latency_nanoseconds(row, unit)
    if values is None:
        return None
    try:
        iterations = int(row["iterations"])
        warmup = int(row["warmup"])
    except (KeyError, ValueError):
        return None
    ordered = [values[name] for name in IVSHMEM_LATENCY_ORDERED]
    average = values["avg"]
    if iterations <= 0 or warmup < 0 or average <= 0 or ordered[0] <= 0:
        return None
    if any(left > right for left, right in zip(ordered, ordered[1:])):
        return None
    if not ordered[0] <= average <= ordered[-1]:
        return None
    return IvshmemLatencySample(iterations, warmup, values)


class IvshmemLatencySelection(NamedTuple):
    details: list[dict[str, str]]
    values_ns: dict[str, int] | None
    conflict: bool


def _select_ivshmem_latency(rows: list[dict[str, str]]) -> IvshmemLatencySelection:
    """Select one measurement while keeping every valid row in its original unit."""
    details = []
    selected = None
    conflict = False
    for row in rows:
        sample = ivshmem_latency_sample(row)
        if sample is None:
            continue
        status = "not published: notify must be poll"
        if row["notify"] == IVSHMEM_LATENCY_PUBLISHED_NOTIFY:
            # Replayed console lines must agree on the run parameters and all
            # six integer durations, even across the two log formats.
            if selected is None:
                selected = sample
                status = "published"
            elif sample == selected:
                status = "not published: duplicate poll sample"
            else:
                conflict = True
        details.append({**row, IVSHMEM_LATENCY_PUBLISH_STATUS_FIELD: status})

    if conflict:
        for detail in details:
            if detail["notify"] == IVSHMEM_LATENCY_PUBLISHED_NOTIFY:
                detail[IVSHMEM_LATENCY_PUBLISH_STATUS_FIELD] = (
                    "not published: conflicting poll samples"
                )
        return IvshmemLatencySelection(details, None, True)
    return IvshmemLatencySelection(details, selected.values_ns if selected else None, False)


RUNTIME_MEMORY_MARKER = "ARCEOS_RUNTIME_MEMORY_RESULT"
RUNTIME_MEMORY_PATTERN = re.compile(
    r"linux_pss_mib=(?P<linux>\S+) arceos_pss_mib=(?P<arceos>\S+) "
    r"reduction_percent=(?P<reduction>\S+)"
)
STARRY_SYSBENCH_PATTERN = re.compile(
    r"\bMETRIC\s+(?P<case>\S+)\s+events_per_second\s+(?P<value>[-+]?\d+(?:\.\d+)?)(?!\S)"
)
STARRY_BLOCK_IO_PATTERN = re.compile(
    r"\bBLOCK_BENCH_RESULT\s+op=(?P<case>\S+)\s+(?:\S+\s+)*?mib_s=(?P<value>[-+]?\d+(?:\.\d+)?)(?!\S)"
)
STARRY_BLOCK_RW_PATTERN = re.compile(
    r"block-rw-bench:\s+case=(?P<case>\S+)(?P<fields>.*)"
)
STARRY_BLOCK_RW_RESULT_PATTERN = re.compile(
    r"block-rw-bench:\s+result\s+case=(?P<case>\S+)(?P<fields>.*)"
)
STARRY_BLOCK_RW_CONFIG_PATTERN = re.compile(
    r"block-rw-bench:\s+io_model=\S+\s+write_scope=\S+\s+"
    r"fsync=(?P<fsync>\S+)\s+request_bytes=(?P<request_bytes>\S+)\s+"
    r"max_transfer_bytes=(?P<max_transfer_bytes>\S+)\s+"
    r"boundary_coverage=(?P<boundary_coverage>\S+)\s+"
)
STARRY_BLOCK_RW_SUMMARY_METRICS = (
    ("write_mib_s", "MiB/s"),
    ("read_mib_s", "MiB/s"),
)
STARRY_BLOCK_RW_RESULT_METRICS = (
    ("write_bytes_per_sec", "B/s"),
    ("read_bytes_per_sec", "B/s"),
    ("write_p50_ns", "ns"),
    ("write_p95_ns", "ns"),
    ("write_p99_ns", "ns"),
    ("read_p50_ns", "ns"),
    ("read_p95_ns", "ns"),
    ("read_p99_ns", "ns"),
)
STARRY_COMPILE_PATTERN = re.compile(
    r"\bCOMPILE_SIM_RESULT\s+jobs=(?P<jobs>\d+)\s+(?:\S+\s+)*?median_us=(?P<value>\d+)(?!\S)"
)
STARRY_COMPILE_SPEEDUP_PATTERN = re.compile(
    r"\bCOMPILE_SIM_SPEEDUP\s+(?:\S+\s+)*?speedup_milli=(?P<value>\d+)(?!\S)"
)
STARRY_HACKBENCH_PATTERN = re.compile(
    r"\bLTP_HACKBENCH_RESULT\s+mode=(?P<mode>\S+)\s+cpus=(?P<cpus>\d+)\s+(?:\S+\s+)*?median_us=(?P<value>\d+)(?!\S)"
)
STARRY_HACKBENCH_SPEEDUP_PATTERN = re.compile(
    r"\bLTP_HACKBENCH_SPEEDUP\s+mode=(?P<mode>\S+)\s+(?:\S+\s+)*?speedup_milli=(?P<value>\d+)(?!\S)"
)
STARRY_NETSTRESS_PATTERN = re.compile(
    r"\bLTP_NETSTRESS_RESULT\s+case=(?P<case>\S+)\s+median_ms=(?P<value>[-+]?\d+(?:\.\d+)?)(?!\S)"
)
STARRY_WAKEUP_PATTERN = re.compile(
    r"\bWAKEUP_LATENCY_RESULT\s+(?P<payload>\{.*\})"
)
STARRY_UVC_PATTERN = re.compile(
    r"UVC_RKNN_BENCH_RESULT\s+(?P<fields>.*)"
)
STARRY_TENNIS_PATTERN = re.compile(
    r"AKARS_TENNIS_BENCH_RESULT\s+(?P<fields>.*)"
)
STARRY_TENNIS_STAGES = (
    "decode",
    "resize",
    "preprocess",
    "forward",
    "postprocess",
    "total",
)
STARRY_TENNIS_STATS = ("avg", "p50", "p95")
STARRY_TENNIS_BENCH_FIELDS = (
    "pipeline",
    "measured_runs",
    "images",
    "samples",
) + tuple(
    f"{stage}_us_{stat}"
    for stage in STARRY_TENNIS_STAGES
    for stat in STARRY_TENNIS_STATS
)
STARRY_NETWORK_PATTERN = re.compile(
    r"\bSTARRY_NETWORK_BENCH_RESULT\s+case=(?P<case>\S+)\s+direction=(?P<direction>\S+)\s+median_mbps=(?P<value>[-+]?\d+(?:\.\d+)?)(?!\S)"
)
STARRY_UVC_FPS_PATTERN = re.compile(r"uvc-fps:\s+done\s+(?P<fields>.*)")
COMPONENT_CHECK_MODES = {
    "arceos-performance-component-load-orangepi-5-plus": "load",
    "arceos-performance-component-call-orangepi-5-plus": "call",
}
COMPONENT_CALL_HEADER = (
    "component_bench rounds=31 iterations_per_round=100000 "
    "metric=median_paired_batch_mean_per_call_ns"
)
COMPONENT_CALL_METRIC_NAMES = (
    "component_minus_inline_median_ns_per_call",
    "direct_minus_inline_median_ns_per_call",
    "extra_abstraction_median_ns_per_call",
)
COMPONENT_BENCH_SUCCESS_MARKER = "COMPONENT_BENCH_OK"
COMPONENT_DYNAMIC_MODULES = (
    "ax-sched-rr",
    "ax-timer-list",
    "ax-memory-set",
    "ax-io",
    "ax-cpumask",
)
COMPONENT_DYNAMIC_PHASES = ("load", "init", "load_to_ready")
COMPONENT_DYNAMIC_ROUNDS = 31
COMPONENT_CALL_LABELS = {
    "component_minus_inline_median_ns_per_call": "Component - inline",
    "direct_minus_inline_median_ns_per_call": "Direct - inline",
    "extra_abstraction_median_ns_per_call": "Component - direct",
}
COMPONENT_SUMMARY_HEADER = "ArceOS  /  OrangePi 5 Plus  ·  1 CPU"
COMPONENT_DYNAMIC_HEADER = re.compile(
    r"component_dynamic_load module=(?P<module>[a-z-]+) format=elf64-aarch64 "
    rf"bytes=[1-9][0-9]* rounds={COMPONENT_DYNAMIC_ROUNDS}"
)
COMPONENT_DURATION_US = r"(?:0|[1-9][0-9]*)\.[0-9]{3}"
COMPONENT_DYNAMIC_SAMPLE = re.compile(
    r"component_dynamic_sample module=(?P<module>[a-z-]+) round=(?P<round>[1-9][0-9]*) "
    rf"load_us=(?P<load>{COMPONENT_DURATION_US}) init_us=(?P<init>{COMPONENT_DURATION_US}) "
    rf"us=(?P<load_to_ready>{COMPONENT_DURATION_US}) unit=μs "
    r"base=0x(?P<base>[0-9a-f]{1,16}) entry=0x(?P<entry>[0-9a-f]{1,16}) "
    r"relocations=[1-9][0-9]* ready=1"
)
COMPONENT_DYNAMIC_METRIC_PREFIX = re.compile(r"ax[_-][a-zA-Z0-9_-]+_dynamic_")
COMPONENT_DYNAMIC_SUCCESS_MARKER = "COMPONENT_DYNAMIC_LOAD_OK"
COMPONENT_RESULT_PREFIXES = COMPONENT_CALL_METRIC_NAMES + (
    "component_bench ",
    "component_dynamic_",
    "COMPONENT_BENCH_",
    "COMPONENT_DYNAMIC_",
    # Reject stale simulated-load records, including mixed old/new logs.
    "component_load",
    "COMPONENT_LOAD_",
)
FIELD_PATTERN = re.compile(r"(?P<key>[A-Za-z_][A-Za-z0-9_]*)=(?P<value>\[[^\]]*\]|\S+)")

LINE_PREFIXES = ("[VM 1] ", "[test_output] ")
ANSI_ESCAPE_PATTERN = re.compile(
    r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))"
)
TG_BENCH_PATTERN = re.compile(
    r"TG_BENCH_(?P<phase>BEGIN|END) "
    r"os=(?P<os>linux|starry) "
    r"case=(?P<case>\S+)"
)
TG_BENCH_BOUNDARY_CANDIDATE_PATTERN = re.compile(
    r"^TG_BENCH_(?:BEGIN|END)(?:\s|$)"
)
STARRY_FAILURE_PATTERN = re.compile(
    r"^(?:"
    r"ARCEOS_PANIC_EMERGENCY\b|"
    r"BLOCK_BENCH_APP_FAILED\b|BLOCK_BENCH_MISMATCH\b|"
    r"COMPILE_SIM_BENCH_FAILED\b|"
    r"LTP_HACKBENCH_APP_FAILED\b|LTP_NETSTRESS_APP_FAILED\b|"
    r"T(?:FAIL|BROK|CONF|WARN):|"
    r"WAKEUP_LATENCY_APP_FAILED\b|WAKEUP_LATENCY_SKIP\s+|"
    r"SYSBENCH_(?:BOARD_)?FAILED\b|SYSBENCH_HAS_FAILURES\b|"
    r"block-rw-bench: error:|"
    r"block-rw-bench: .*verify=(?:fail|mismatch)\b|"
    r"[A-Z0-9_]*BLOCK_RW_BENCH[A-Z0-9_]*FAILED\b|"
    r"STARRY_NETWORK_BENCH_FAILED\b|"
    r"LINUX_RT_[A-Z0-9_]+_FAILED\b|"
    r"STARRY_AKA00_TENNIS_BENCH_FAILED\b|"
    r"AKARS_TENNIS_VALIDATE_FAIL\b|"
    r".*(?:CVI_NN_(?:RegisterModel|Forward) failed|"
    r"error while loading shared libraries)\b|"
    r"UVC_(?:SESSION_ASSET|HELPER|FRAME_VALIDATION)_FAILED\b|"
    r"uvc-fps: (?:error|save error):|"
    r"UVC_RKNN_(?:VALIDATE_(?:FAIL|FAILED)|(?:BENCH|STREAM)_FAILED)\b|"
    r"rknn_init fail!|read_image fail!|inference_yolov8_model fail!"
    r")",
    re.IGNORECASE,
)
GENERIC_STARRY_FAILURE_PATTERN = re.compile(
    r"\b(?:kernel panic|kernel panicked|panicked at|segmentation fault|sigsegv)\b",
    re.IGNORECASE,
)
FORMAL_STARRY_CHECKS = {
    "starry-performance-block-io-x86-64": ("benchmark/block-io-bench", "block-io"),
    "starry-performance-compile-sim": ("benchmark/qemu/compile-sim-bench", "compile-sim"),
    "starry-performance-ltp-hackbench": ("benchmark/qemu/ltp-hackbench", "hackbench"),
    "starry-performance-ltp-netstress": ("benchmark/qemu/ltp-netstress", "netstress"),
    "starry-performance-wakeup-latency": ("benchmark/wakeup-latency-bench", "wakeup"),
    "starry-performance-sysbench": ("benchmark/sysbench", "sysbench"),
    "starry-performance-block-rw-orangepi-5-plus": ("benchmark/block-rw-bench", "block-rw"),
    "starry-performance-network-throughput-orangepi-5-plus": ("benchmark/network-throughput", "network"),
    "starry-performance-uvc-orangepi-5-plus": ("benchmark/orangepi-5-plus-uvc", "uvc"),
    "starry-performance-uvc-rknn-orangepi-5-plus": ("benchmark/orangepi-5-plus-uvc-rknn", "uvc-rknn"),
}
MANUAL_STARRY_CHECKS = {
    "starry-performance-sysbench-board": ("benchmark/sysbench", "sysbench-board"),
    "starry-performance-aka00-tennis-yolo": (
        "benchmark/aka00-tennis-yolo",
        "tennis-yolo",
    ),
}
STARRY_PAIRED_CHECKS = {**FORMAL_STARRY_CHECKS, **MANUAL_STARRY_CHECKS}
FORMAL_AXVISOR_CHECKS = {
    "test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf": (
        "vcpu-perf",
        "vcpu_perf::tests",
        "guest_throughput_under_host_contention",
    ),
    "test-axvisor-self-hosted-board-orangepi-5-plus-task-switch": (
        "task-switch",
        "task_switch::tests",
        "fifo_guest_task_switch_measurement",
    ),
}
FORMAL_AXVISOR_FAILURE_PATTERN = re.compile(
    r"(?:^AXVM_TEST_FAILED\b|^AXTEST_SUITE_FAIL\b|^not ok\b|"
    r"^VCPU_PERF_FAIL\b|^BENCHER_[A-Z0-9_]+_FAILED\b|"
    r"\bpanicked at\b|\bkernel panic(?:ked)?\b)",
    re.IGNORECASE,
)
TASK_SWITCH_PROFILE_MARKER = "TASK_SWITCH_PROFILE=pmu"
VCPU_PERF_WINDOWS = 5
VCPU_PERF_SAMPLES = VCPU_PERF_WINDOWS + 1
TASK_SWITCH_ROUNDS = 30
STRICT_STARRY_CONFIG_PREFIXES = {
    "SYSBENCH_BEGIN ": ("sysbench_begins", "fields"),
    "ENV affinity=": ("sysbench_affinity_lines", "line"),
    "ENV bundle_sha256=": ("sysbench_hash_lines", "line"),
    "AKARS_TENNIS_PIPELINE ": ("tennis_pipelines", "fields"),
    "AKARS_TENNIS_WARMUP_DONE ": ("tennis_warmups", "fields"),
    "AKARS_TENNIS_RESULT ": ("tennis_results", "fields"),
    "AKARS_TENNIS_DET ": ("tennis_detections", "fields"),
    "AKARS_TENNIS_TIMING ": ("tennis_timings", "fields"),
    "AKARS_TENNIS_VALIDATE_PASS ": ("tennis_validated", "fields"),
    "BLOCK_BENCH_CONFIG ": ("block_io_configs", "fields"),
    "COMPILE_SIM_CONFIG ": ("compile_configs", "fields"),
    "COMPILE_SIM_TOPOLOGY ": ("compile_topologies", "fields"),
    "LTP_HACKBENCH_CONFIG ": ("hackbench_configs", "fields"),
    "LTP_NETSTRESS_ENV ": ("netstress_envs", "fields"),
    "WAKEUP_LATENCY_METADATA ": ("wakeup_metadata", "json"),
    "block-rw-bench: io_model=": ("block_rw_configs", "fields"),
    "block-rw-bench: done ": ("block_rw_done", "fields"),
    "Profile: ": ("network_profiles", "line"),
    "Isolation: ": ("network_isolations", "line"),
    "uvc-fps: selected mode ": ("uvc_selected", "fields"),
    "uvc-fps: lifecycle PASS ": ("uvc_lifecycle", "fields"),
    "uvc-fps: done ": ("uvc_done", "fields"),
}
STARRY_NETSTRESS_CASES = (
    "tcp-rr",
    "tcp-rr-parallel",
    "tcp-large",
    "tcp-connect-rr",
    "udp-rr",
    "udp-rr-parallel",
)
STARRY_WAKEUP_POLICIES = ("other", "fifo")
STARRY_WAKEUP_CASES = (
    "thread_futex_same_cpu",
    "thread_futex_cross_cpu",
    "process_futex_cross_cpu",
    "absolute_timer_same_cpu",
    "clock_pair",
    "getpid",
    "futex_wait_mismatch",
    "futex_wake_empty",
    "sched_yield_no_peer",
    "sched_yield_handoff",
)
STARRY_NETWORK_CASES = (
    ("T01", "tx"),
    ("T02", "rx"),
    ("T03", "tx"),
    ("T03", "rx"),
    ("T04", "tx"),
    ("T05", "tx"),
    ("T06", "tx"),
    ("T07", "rx"),
)

COLUMN_ORDER = (
    "status",
    "index",
    "samples_per_direction",
    "avg_cycles",
    "min_cycles",
    "max_cycles",
    "blocks",
    "elapsed_ns",
    "timer_wakes",
    "checksum",
    "blocks_per_second",
    "baseline",
    "threshold",
    "samples",
    "mode",
    "cases",
    "testTime",
    "bytes",
    "chunks",
    "sent_bytes",
    "received_bytes",
    "verified_chunks",
    "frame_bytes",
    "iterations",
    "roundtrips",
    "verified",
    "warmup",
    "min_ns",
    "avg_ns",
    "p50_ns",
    "p95_ns",
    "p99_ns",
    "max_ns",
    "min_us",
    "avg_us",
    "p50_us",
    "p95_us",
    "p99_us",
    "max_us",
    "notify",
    IVSHMEM_LATENCY_PUBLISH_STATUS_FIELD,
)


def parse_fields(text: str) -> dict[str, str]:
    return {match.group("key"): match.group("value") for match in FIELD_PATTERN.finditer(text)}


def strip_line_prefixes(line: str) -> str:
    line = ANSI_ESCAPE_PATTERN.sub("", line)
    for prefix in LINE_PREFIXES:
        line = line.removeprefix(prefix)
    return line.strip()


def markdown_table(title: str, headers: list[str], rows: list[list[str]]) -> str:
    lines = [
        f"#### {title}",
        "",
        f"| {' | '.join(headers)} |",
        f"| {' | '.join('---' for _ in headers)} |",
    ]
    for row in rows:
        lines.append(f"| {' | '.join(row)} |")
    return "\n".join(lines)


def key_value_table(title: str, rows: list[dict[str, str]]) -> str:
    keys = [key for key in COLUMN_ORDER if any(key in row for row in rows)]
    keys.extend(sorted({key for row in rows for key in row} - set(keys)))
    return markdown_table(title, keys, [[row.get(key, "") for key in keys] for row in rows])


def human_datasize(value: int) -> str:
    for unit, factor in (("MiB", 1 << 20), ("KiB", 1 << 10)):
        if value >= factor and value % factor == 0:
            return f"{value // factor} {unit}"
    return str(value)


def ivshmem_case_table(cases: list[dict[str, str]], *, roundtrip: bool) -> str:
    if roundtrip:
        title = "IVSHMEM roundtrip per-case bandwidth"
        headers = ["datasize", "Linux send (MiB/s)", "Linux receive (MiB/s)", "testTime"]
    else:
        title = "IVSHMEM benchmark per-case bandwidth"
        headers = ["datasize", "sendBandwidth (MB/s)", "receiveBandwidth (MB/s)", "testTime"]
    rows = [
        [
            f"{case['datasize']} ({human_datasize(int(case['datasize']))})",
            case["send"],
            case["receive"],
            case["test_time"],
        ]
        for case in sorted(cases, key=lambda case: int(case["datasize"]))
    ]
    return markdown_table(title, headers, rows)


def _parse_dynamic_sample(line: str, module: str, round_number: int) -> dict[str, int]:
    sample = COMPONENT_DYNAMIC_SAMPLE.fullmatch(line)
    context = f"ArceOS component benchmark {module} round {round_number}"
    if not sample or sample["module"] != module or sample["round"] != str(round_number):
        raise ValueError(f"invalid sample for {context}")
    # ELF file length is not the mapped code range. The loader checks
    # executable segment membership; here we can check the lower bound.
    if not 0 < int(sample["base"], 16) <= int(sample["entry"], 16):
        raise ValueError(f"invalid addresses for {context}")
    # Exactly three fractional digits: check the sum in integer nanoseconds.
    ns = {phase: int(sample[phase].replace(".", "")) for phase in COMPONENT_DYNAMIC_PHASES}
    if ns["load"] == 0 or ns["load"] + ns["init"] != ns["load_to_ready"]:
        raise ValueError(f"invalid phase durations for {context}")
    return ns


def _dynamic_metric_name(module: str, phase: str) -> str:
    return f"{module.replace('-', '_')}_dynamic_{phase}_median_us"


def _parse_dynamic_load(lines: list[str]) -> list[dict[str, str]]:
    records = iter(lines)
    modules = COMPONENT_DYNAMIC_MODULES
    for module in modules:
        header = COMPONENT_DYNAMIC_HEADER.fullmatch(next(records, ""))
        if not header or header["module"] != module:
            raise ValueError(f"invalid ArceOS component benchmark header for {module}")

    samples = {module: [] for module in modules}
    for index in range(COMPONENT_DYNAMIC_ROUNDS):
        start = index % len(modules)
        for module in modules[start:] + modules[:start]:
            samples[module].append(_parse_dynamic_sample(next(records, ""), module, index + 1))

    metrics = []
    for module in modules:
        for phase in COMPONENT_DYNAMIC_PHASES:
            name = _dynamic_metric_name(module, phase)
            # Median of totals is not generally the sum of the two phase medians.
            durations = sorted(sample[phase] for sample in samples[module])
            median_ns = durations[COMPONENT_DYNAMIC_ROUNDS // 2]
            median = f"{median_ns // 1000}.{median_ns % 1000:03d}"
            if next(records, "") != f"{name}={median} μs":
                raise ValueError(f"invalid ArceOS component benchmark median for {name}")
            if f"{float(median):.3f}" != median:
                raise ValueError(f"ArceOS component benchmark {name} exceeds JSON number precision")
            metrics.append({"name": name, "unit": "μs", "value": median})

    if next(records, "") != COMPONENT_DYNAMIC_SUCCESS_MARKER or next(records, None) is not None:
        raise ValueError("incomplete or unsuccessful ArceOS component benchmark dynamic load")
    return metrics


def parse_component_benchmarks(log_text: str, mode: str | None) -> list[dict[str, str]]:
    # Collect both protocols, including obsolete records. Filtering by mode
    # here would silently accept a combined run as two independent results.
    lines = []
    for raw_line in log_text.splitlines():
        line = strip_line_prefixes(raw_line)
        if line.startswith(COMPONENT_RESULT_PREFIXES) or COMPONENT_DYNAMIC_METRIC_PREFIX.match(line):
            lines.append(line)
    if mode is None and not lines:
        return []
    if mode not in ("load", "call"):
        raise ValueError("unexpected ArceOS component benchmark result for this check")
    if not lines:
        raise ValueError(f"missing ArceOS component benchmark result for {mode}")
    if mode == "load":
        return _parse_dynamic_load(lines)

    call_count = len(COMPONENT_CALL_METRIC_NAMES)
    if (
        len(lines) != call_count + 2
        or lines[0] != COMPONENT_CALL_HEADER
        or lines[-1] != COMPONENT_BENCH_SUCCESS_MARKER
    ):
        raise ValueError("incomplete or unsuccessful ArceOS component benchmark call result")
    values = {}
    for line in lines[1:-1]:
        name, _, value = line.partition("=")
        name, value = name.strip(), value.strip()
        if (
            name not in COMPONENT_CALL_METRIC_NAMES
            or name in values
            or not re.fullmatch(r"[-+]?[0-9]+(?:\.[0-9]+)?", value)
            or not math.isfinite(float(value))
        ):
            raise ValueError("invalid ArceOS component benchmark call metric")
        values[name] = value

    return [
        {"name": name, "unit": "ns", "value": values[name]}
        for name in COMPONENT_CALL_METRIC_NAMES
    ]


def display_three_decimals(value: str) -> str:
    if re.fullmatch(r"-?[0-9]+\.[0-9]{3}", value):
        return value
    return f"{float(value):.3f}"


def _component_rows(mode: str, metrics: list[dict[str, str]]) -> list[list[str]]:
    values = {metric["name"]: display_three_decimals(metric["value"]) for metric in metrics}
    if mode == "call":
        return [[COMPONENT_CALL_LABELS[name], values[name]] for name in COMPONENT_CALL_METRIC_NAMES]
    return [
        [module, *(values[_dynamic_metric_name(module, phase)] for phase in COMPONENT_DYNAMIC_PHASES)]
        for module in COMPONENT_DYNAMIC_MODULES
    ]


def component_report_section(mode: str, metrics: list[dict[str, str]]) -> str:
    rows = _component_rows(mode, metrics)
    if mode == "call":
        return markdown_table("Call overhead (median, ns/call)", ["Metric", "ns/call"], rows)
    return markdown_table(
        "Dynamic loading (median, μs)",
        ["Component", "ELF load", "Init + check", "**To ready**"],
        [[module, load, init, f"**{ready}**"] for module, load, init, ready in rows],
    )


def _component_mode(check_id: str) -> str | None:
    mode = COMPONENT_CHECK_MODES.get(check_id)
    if mode is None and check_id.startswith("arceos-performance-component-"):
        raise ValueError(f"unsupported ArceOS component benchmark check: {check_id}")
    return mode


def _paired_starry_section(pair: dict[str, object]) -> str:
    rows = []
    for starry, linux in zip(pair["starry"], pair["linux"]):
        ratio = ""
        if linux["value"] != 0:
            quotient = starry["value"] / linux["value"]
            if math.isfinite(quotient):
                ratio = f"{quotient:.4f}"
        rows.append(
            [
                str(starry["name"]),
                str(starry["unit"]),
                str(starry["value"]),
                str(linux["value"]),
                ratio,
            ]
        )
    table = markdown_table(
        "Starry benchmark metrics",
        ["name", "unit", "Starry", "Linux", "Starry / Linux"],
        rows,
    )
    return f"{table}\n\nRatio = Starry / Linux; ratio is blank when Linux = 0."


def _paired_starry_metrics(pair: dict[str, object]) -> list[dict[str, object]]:
    metrics: list[dict[str, object]] = []
    for starry, linux in zip(pair["starry"], pair["linux"]):
        metrics.append(dict(starry))
        metrics.append(
            {
                "name": f"linux/{starry['name']}",
                "unit": linux["unit"],
                "value": linux["value"],
            }
        )
    return metrics


def _reject_mixed_starry_pair(log_text: str) -> None:
    for raw_line in log_text.splitlines():
        line = strip_line_prefixes(raw_line)
        marker, _, _fields = line.partition(" ")
        if (
            line.startswith(COMPONENT_RESULT_PREFIXES)
            or COMPONENT_DYNAMIC_METRIC_PREFIX.match(line)
            or TASK_SWITCH_PATTERN.search(line)
            or VCPU_SAMPLE_PATTERN.search(line)
            or VCPU_RESULT_PATTERN.search(line)
            or IVSHMEM_CASE_PATTERN.search(line)
            or IVSHMEM_LATENCY_PATTERN.search(line)
            or IVSHMEM_RESULT_PATTERN.search(line)
            or marker == RUNTIME_MEMORY_MARKER
        ):
            raise ValueError(
                "mixed paired Starry benchmark and unrelated performance results"
            )


def _parse_results(
    log_text: str, mode: str | None, *, boundaries_checked: bool = False
):
    component_metrics = parse_component_benchmarks(log_text, mode)
    axvisor_results = parse_log(log_text)
    starry_metrics = (
        _scan_starry_benchmarks(log_text)["metrics"]
        if boundaries_checked
        else render_starry_benchmarks(log_text)
    )
    if mode and (any(axvisor_results) or starry_metrics):
        raise ValueError("mixed ArceOS component benchmark and unrelated performance results")
    return component_metrics, axvisor_results, starry_metrics


def render_component_summary(log_text: str, mode: str) -> str:
    metrics, _, _ = _parse_results(log_text, mode)
    rows = _component_rows(mode, metrics)
    if mode == "call":
        label_width = max(len(label) for label, _ in rows)
        value_width = max(len(value) for _, value in rows)
        return "\n".join([
            COMPONENT_SUMMARY_HEADER,
            f"PASS  {len(rows)} call metrics",
            "",
            "Call overhead  ·  median (ns/call)",
            *(f"{label:<{label_width}}  {value:>{value_width}}" for label, value in rows),
        ])

    header = ["Component", "ELF load", "Init + check", "To ready"]
    widths = [max(map(len, column)) for column in zip(header, *rows)]

    def loading_line(cells: list[str]) -> str:
        return cells[0].ljust(widths[0]) + "".join(
            "  " + cells[column].rjust(widths[column]) for column in range(1, len(cells))
        )

    loading_header = loading_line(header)
    components = len(COMPONENT_DYNAMIC_MODULES)
    samples = components * COMPONENT_DYNAMIC_ROUNDS
    return "\n".join([
        COMPONENT_SUMMARY_HEADER,
        f"PASS  {components} components  ·  {COMPONENT_DYNAMIC_ROUNDS} rounds  "
        f"·  {samples}/{samples} samples",
        "",
        "Dynamic loading  ·  median (μs)",
        loading_header,
        "-" * len(loading_header),
        *(loading_line(row) for row in rows),
    ])


def _runtime_memory_metrics(
    log_text: str,
    check_id: str,
    mode: str | None,
    axvisor_results,
    starry_metrics: list[dict[str, object]],
) -> list[dict[str, object]]:
    metrics = render_arceos_benchmarks(log_text)
    if mode:
        if metrics:
            raise ValueError("mixed ArceOS component and runtime-memory benchmark results")
        return []
    if check_id.startswith("arceos-performance-") and not metrics:
        raise ValueError("missing formal ArceOS benchmark result")
    if metrics and (any(axvisor_results) or starry_metrics):
        raise ValueError(
            "mixed ArceOS runtime-memory benchmark and unrelated performance results"
        )
    return metrics


def _parse_report_data(check_id: str, log_text: str) -> dict[str, object]:
    pair = _parse_formal_starry_pair(check_id, log_text)
    if pair is not None:
        _reject_mixed_starry_pair(log_text)
        return {"kind": "starry_pair", "pair": pair}

    mode = _component_mode(check_id)
    component_metrics, axvisor_results, starry_metrics = _parse_results(
        log_text, mode, boundaries_checked=True
    )
    runtime_metrics = _runtime_memory_metrics(
        log_text, check_id, mode, axvisor_results, starry_metrics
    )
    task_switch_prefix = _validate_formal_axvisor_contract(
        check_id,
        log_text,
        component_metrics,
        axvisor_results,
        starry_metrics,
        runtime_metrics,
    )
    return {
        "kind": "generic",
        "mode": mode,
        "component_metrics": component_metrics,
        "axvisor_results": axvisor_results,
        "ivshmem_latency": _select_ivshmem_latency(axvisor_results[-1]),
        "starry_metrics": starry_metrics,
        "runtime_metrics": runtime_metrics,
        "task_switch_prefix": task_switch_prefix,
    }


def _render_report_from_data(
    data: dict[str, object], check_id: str, check_name: str, metric_family: str | None = None
) -> str:
    if data["kind"] == "starry_pair":
        if metric_family and STARRY_PAIRED_CHECKS[check_id][1] != metric_family:
            raise ValueError(f"unexpected Starry benchmark metrics for {metric_family}")
        pair = data["pair"]
        return "\n".join(
            [
                f"### {check_name}",
                "",
                f"`{check_id}`",
                "",
                _paired_starry_section(pair),
                "",
            ]
        )

    mode = data["mode"]
    component_metrics = data["component_metrics"]
    axvisor_results = data["axvisor_results"]
    starry_metrics = data["starry_metrics"]
    runtime_metrics = data["runtime_metrics"]
    task_switch_prefix = data.get("task_switch_prefix", "task-switch")
    task_switch_title = (
        "Task switch cycles (PMU, no GPIO)"
        if task_switch_prefix == "task-switch-pmu"
        else "Task switch cycles (per group)"
    )
    (
        vcpu_samples,
        vcpu_results,
        ivshmem_cases,
        ivshmem_results,
        task_switch_groups,
        ivshmem_latency,
    ) = axvisor_results
    roundtrip_cases = [case for case in ivshmem_cases if case.get("mode") == "roundtrip"]
    legacy_cases = [case for case in ivshmem_cases if "mode" not in case]
    latency_detail_rows = data["ivshmem_latency"].details
    # The microsecond and the legacy nanosecond batches never share a table:
    # each section title carries the unit of every number it lists.
    latency_us_rows = [
        row for row in latency_detail_rows if ivshmem_latency_row_unit(row) == "us"
    ]
    latency_ns_rows = [
        row for row in latency_detail_rows if ivshmem_latency_row_unit(row) == "ns"
    ]
    rejected_latency = len(ivshmem_latency) - len(latency_detail_rows)

    if metric_family and not any(
        item["name"].startswith(f"{metric_family}/") for item in starry_metrics
    ):
        raise ValueError(f"missing Starry benchmark metrics for {metric_family}")

    sections = [
        section
        for section in (
            key_value_table(task_switch_title, task_switch_groups)
            if task_switch_groups
            else "",
            key_value_table("vCPU samples (per window)", vcpu_samples)
            if vcpu_samples
            else "",
            key_value_table("vCPU throughput result", vcpu_results)
            if vcpu_results
            else "",
            ivshmem_case_table(legacy_cases, roundtrip=False) if legacy_cases else "",
            ivshmem_case_table(roundtrip_cases, roundtrip=True) if roundtrip_cases else "",
            key_value_table("IVSHMEM latency metrics (us)", latency_us_rows)
            if latency_us_rows
            else "",
            key_value_table("IVSHMEM latency metrics (ns)", latency_ns_rows)
            if latency_ns_rows
            else "",
            f"> 已忽略 {rejected_latency} 条不一致的 IVSHMEM 延迟样本"
            if rejected_latency
            else "",
            key_value_table("IVSHMEM benchmark result", ivshmem_results)
            if ivshmem_results
            else "",
            component_report_section(mode, component_metrics) if mode else "",
            markdown_table(
                "ArceOS benchmark metrics" if runtime_metrics else "Starry benchmark metrics",
                ["name", "unit", "value"],
                [
                    [str(item["name"]), str(item["unit"]), str(item["value"])]
                    for item in runtime_metrics or starry_metrics
                ],
            )
            if runtime_metrics or starry_metrics
            else "",
        )
        if section
    ]
    if not sections:
        raise ValueError("no supported performance result lines found")

    return "\n".join(
        [
            f"### {check_name}",
            "",
            f"`{check_id}`",
            "",
            "\n\n".join(sections),
            "",
        ]
    )


def render_report(check_id: str, check_name: str, log_text: str, metric_family: str | None = None) -> str:
    data = _parse_report_data(check_id, log_text)
    return _render_report_from_data(data, check_id, check_name, metric_family)


def parse_log(log_text: str) -> tuple[
    list[dict[str, str]], list[dict[str, str]],
    list[dict[str, str]], list[dict[str, str]],
    list[dict[str, str]], list[dict[str, str]],
]:
    vcpu_samples: list[dict[str, str]] = []
    vcpu_results: list[dict[str, str]] = []
    ivshmem_cases: list[dict[str, str]] = []
    ivshmem_results: list[dict[str, str]] = []
    ivshmem_latency: list[dict[str, str]] = []
    task_switch_groups: list[dict[str, str]] = []
    roundtrip = False
    for raw_line in log_text.splitlines():
        line = strip_line_prefixes(raw_line)
        if line == IVSHMEM_ROUNDTRIP_MARKER:
            roundtrip = True
        if match := TASK_SWITCH_PATTERN.search(line):
            task_switch_groups.append(parse_fields(match.group("fields")))
        if match := VCPU_SAMPLE_PATTERN.search(line):
            vcpu_samples.append(parse_fields(match.group("fields")))
        if match := VCPU_RESULT_PATTERN.search(line):
            vcpu_results.append(parse_fields(match.group("fields")))
        if match := IVSHMEM_CASE_PATTERN.search(line):
            case = match.groupdict()
            if roundtrip:
                case["mode"] = "roundtrip"
            ivshmem_cases.append(case)
        if match := IVSHMEM_LATENCY_PATTERN.search(line):
            # A statistics line names either the `*_us` or the `*_ns` fields.
            # Keep the original notify token when present, and make historical
            # rows without one explicit so publication never guesses poll.
            row = {key: value for key, value in match.groupdict().items() if value is not None}
            row.setdefault("notify", IVSHMEM_LATENCY_UNKNOWN_NOTIFY)
            ivshmem_latency.append(row)
        if match := IVSHMEM_RESULT_PATTERN.search(line):
            fields = {"status": match.group("status")}
            fields.update(parse_fields(match.group("fields")))
            ivshmem_results.append(fields)
            roundtrip = False
    return (
        vcpu_samples,
        vcpu_results,
        ivshmem_cases,
        ivshmem_results,
        task_switch_groups,
        ivshmem_latency,
    )


def metric_datasize(datasize: str) -> str:
    return human_datasize(int(datasize)).replace(" ", "")


def _validate_ivshmem_publication(check_id: str, data: dict[str, object]) -> None:
    selection = data.get("ivshmem_latency")
    if selection is None:
        return
    if selection.conflict:
        raise ValueError(f"conflicting poll IVSHMEM latency results for {check_id or 'input log'}")
    if (
        selection.values_ns is None
        and check_id.startswith(IVSHMEM_LATENCY_FORMAL_CHECK_PREFIX)
        and check_id.endswith(IVSHMEM_LATENCY_FORMAL_CHECK_SUFFIXES)
    ):
        raise ValueError(
            f"missing valid poll IVSHMEM latency result for formal board benchmark: {check_id}"
        )


def _render_benchmarks_from_data(data: dict[str, object]) -> list[dict[str, object]]:
    if data["kind"] == "starry_pair":
        return _paired_starry_metrics(data["pair"])

    component_metrics = data["component_metrics"]
    axvisor_results = data["axvisor_results"]
    starry_metrics = data["starry_metrics"]
    runtime_metrics = data["runtime_metrics"]
    task_switch_prefix = data.get("task_switch_prefix", "task-switch")
    if runtime_metrics:
        return runtime_metrics
    (
        _,
        vcpu_results,
        ivshmem_cases,
        _,
        task_switch_groups,
        _,
    ) = axvisor_results
    benchmarks: list[dict[str, object]] = []
    for result in vcpu_results:
        if "blocks_per_second" in result:
            benchmarks.append(
                {
                    "name": "vcpu-perf/blocks_per_second",
                    "unit": "blocks/s",
                    "value": float(result["blocks_per_second"]),
                }
            )
    for case in sorted(ivshmem_cases, key=lambda case: int(case["datasize"])):
        label = metric_datasize(case["datasize"])
        if case.get("mode") == "roundtrip":
            prefix, direction_prefix, unit = "ivshmem-roundtrip", "linux-", "MiB/s"
        else:
            prefix, direction_prefix, unit = "ivshmem-bench", "", "MB/s"
        benchmarks.append(
            {"name": f"{prefix}/{direction_prefix}send/{label}", "unit": unit, "value": float(case["send"])}
        )
        benchmarks.append(
            {
                "name": f"{prefix}/{direction_prefix}receive/{label}",
                "unit": unit,
                "value": float(case["receive"]),
            }
        )
    for group in sorted(task_switch_groups, key=lambda group: int(group["index"])):
        benchmarks.append(
            {
                "name": f"{task_switch_prefix}/avg_cycles/index-{group['index']}",
                "unit": "cycles",
                "value": float(group["avg_cycles"]),
            }
        )
    values_ns = data["ivshmem_latency"].values_ns
    if values_ns is not None:
        for label in IVSHMEM_LATENCY_STATISTICS:
            benchmarks.append(
                {
                    "name": f"ivshmem-latency/roundtrip/{label}",
                    "unit": "us",
                    "value": values_ns[label] / 1000,
                }
            )
    for metric in component_metrics:
        benchmarks.append(
            {
                "name": f"component-bench/{metric['name']}",
                "unit": metric["unit"],
                "value": float(metric["value"]),
            }
        )
    benchmarks.extend(starry_metrics)
    return benchmarks


def render_benchmarks(log_text: str, check_id: str = "") -> list[dict[str, object]]:
    """Metrics in github-action-benchmark's custom JSON format."""
    data = _parse_report_data(check_id, log_text)
    _validate_ivshmem_publication(check_id, data)
    return _render_benchmarks_from_data(data)


def _append_metric(
    metrics: list[dict[str, object]], name: str, unit: str, value: str | int | float
) -> None:
    if isinstance(value, bool):
        return
    try:
        number = float(value)
    except (TypeError, ValueError, OverflowError):
        return
    if not math.isfinite(number):
        return
    metrics.append({"name": name, "unit": unit, "value": number})


def render_arceos_benchmarks(log_text: str) -> list[dict[str, object]]:
    """Accept one complete formal measurement, never a partial set of metrics."""
    metrics: list[dict[str, object]] = []
    for raw_line in log_text.splitlines():
        marker, _, fields = strip_line_prefixes(raw_line).partition(" ")
        if marker != RUNTIME_MEMORY_MARKER:
            continue
        if metrics:
            raise ValueError("duplicate runtime-memory result")
        match = RUNTIME_MEMORY_PATTERN.fullmatch(fields)
        if not match:
            raise ValueError("invalid runtime-memory fields or units")
        _append_metric(metrics, "runtime-memory/pss/linux", "MiB", match["linux"])
        _append_metric(metrics, "runtime-memory/pss/arceos", "MiB", match["arceos"])
        _append_metric(metrics, "runtime-memory/reduction", "%", match["reduction"])
        if len(metrics) != 3:
            raise ValueError("invalid or non-finite runtime-memory value")
    return metrics


def _block_rw_profile_fields(fields: dict[str, str]) -> str | None:
    if (
        fields["fsync"] == "true"
        and fields["request_bytes"] == "none"
        and fields["boundary_coverage"] == "full"
    ):
        return None
    return (
        f"fsync-{fields['fsync']}-"
        f"boundary-{fields['boundary_coverage']}-"
        f"request-{fields['request_bytes']}-"
        f"max-transfer-{fields['max_transfer_bytes']}"
    )


def _block_rw_profile(line: str) -> str | None:
    match = STARRY_BLOCK_RW_CONFIG_PATTERN.search(line)
    return None if match is None else _block_rw_profile_fields(match.groupdict())


def _scan_fields(text: str, strict: bool, context: str) -> dict[str, str]:
    if not strict:
        return parse_fields(text)
    fields: dict[str, str] = {}
    for match in FIELD_PATTERN.finditer(text):
        key = match.group("key")
        if key in fields:
            raise ValueError(f"{context}: duplicate field {key}")
        fields[key] = match.group("value")
    return fields


def _match_starry(pattern, line: str, strict: bool):
    return pattern.match(line) if strict else pattern.search(line)


def _require_scan_fields(fields: dict[str, object], names: tuple[str, ...], context: str) -> None:
    missing = [name for name in names if name not in fields]
    if missing:
        raise ValueError(f"{context}: missing fields {', '.join(missing)}")


def _strict_int_value(value: object, context: str, minimum: int = 0) -> int:
    if isinstance(value, bool):
        raise ValueError(f"{context}: boolean is not an integer")
    if isinstance(value, int):
        number = value
    elif isinstance(value, str) and re.fullmatch(r"(?:0|[1-9][0-9]*)", value):
        number = int(value)
    else:
        raise ValueError(f"{context}: invalid integer {value!r}")
    if number < minimum:
        raise ValueError(f"{context}: integer below {minimum}: {number}")
    return number


def _strict_scan_int(
    fields: dict[str, object], key: str, context: str, minimum: int = 0
) -> int:
    if key not in fields:
        raise ValueError(f"{context}: missing field {key}")
    return _strict_int_value(fields[key], f"{context} {key}", minimum)


def _single_starry_record(protocol, key, context):
    records = protocol.get(key, [])
    if len(records) != 1:
        raise ValueError(f"{context}: expected exactly one {key} record")
    return records[0]


def _strict_scan_number(raw: object, context: str) -> float:
    if isinstance(raw, bool):
        raise ValueError(f"{context}: boolean is not numeric")
    try:
        number = float(raw)
    except (TypeError, ValueError) as error:
        raise ValueError(f"{context}: invalid number {raw!r}") from error
    if not math.isfinite(number):
        raise ValueError(f"{context}: non-finite number {raw!r}")
    return number


def _strict_positive_number(raw: object, context: str) -> float:
    number = _strict_scan_number(raw, context)
    if number <= 0:
        raise ValueError(f"{context}: number must be positive")
    return number


def _json_numbers_finite(value: object) -> bool:
    if isinstance(value, float):
        return math.isfinite(value)
    if isinstance(value, list):
        return all(_json_numbers_finite(item) for item in value)
    if isinstance(value, dict):
        return all(_json_numbers_finite(item) for item in value.values())
    return True


def _strict_json_object(text: str, context: str) -> dict[str, object]:
    def reject_constant(value: str) -> None:
        raise ValueError(f"{context}: non-finite JSON constant {value}")

    try:
        payload = json.loads(text, parse_constant=reject_constant)
    except json.JSONDecodeError as error:
        raise ValueError(f"{context}: invalid JSON: {error}") from error
    if not isinstance(payload, dict):
        raise ValueError(f"{context}: expected JSON object")
    if not _json_numbers_finite(payload):
        raise ValueError(f"{context}: non-finite JSON number")
    return payload


def _record_starry_metric(scan, profile, name, unit, raw, strict, context) -> None:
    scan["profiles"].add(profile)
    if not strict:
        _append_metric(scan["metrics"], name, unit, raw)
        return
    if name in scan["metric_names"]:
        raise ValueError(f"{context}: duplicate metric {name}")
    number = _strict_scan_number(raw, f"{context} {name}")
    scan["metric_names"].add(name)
    scan["metrics"].append({"name": name, "unit": unit, "value": number})


def _scan_starry_benchmarks(
    log_text: str, *, strict: bool = False, context: str = "Starry benchmark"
) -> dict[str, object]:
    """Parse Starry result lines once for both history and strict paired checks."""
    scan: dict[str, object] = {
        "metrics": [],
        "metric_names": set(),
        "profiles": set(),
        "protocol": {},
        "failures": [],
    }
    protocol = scan["protocol"]
    block_rw_profile: str | None = None
    sysbench_active: str | None = None

    for raw_line in log_text.splitlines():
        line = strip_line_prefixes(raw_line)
        if strict and (
            STARRY_FAILURE_PATTERN.match(line)
            or GENERIC_STARRY_FAILURE_PATTERN.search(line)
        ):
            scan["failures"].append(line)
            continue
        if strict and line.startswith("METRIC "):
            metric_match = STARRY_SYSBENCH_PATTERN.fullmatch(line)
            if metric_match is None or sysbench_active != metric_match["case"]:
                raise ValueError(f"{context}: invalid or out-of-case sysbench METRIC")

        if line.startswith("block-rw-bench: io_model="):
            block_rw_profile = _block_rw_profile(line)

        if strict:
            for prefix, (key, kind) in STRICT_STARRY_CONFIG_PREFIXES.items():
                if not line.startswith(prefix):
                    continue
                if kind == "json":
                    value = _strict_json_object(line.split(" ", 1)[1], context)
                elif kind == "line":
                    value = line
                else:
                    value = _scan_fields(line, True, context)
                protocol.setdefault(key, []).append(value)
                if key.startswith("tennis_"):
                    protocol.setdefault("tennis_sequence", []).append(key)
                break
            if line.startswith("CASE_BEGIN "):
                name = line.removeprefix("CASE_BEGIN ")
                cases = protocol.setdefault("sysbench_cases", [])
                if not name or sysbench_active is not None or name in cases:
                    raise ValueError(f"{context}: nested or repeated sysbench case {name}")
                cases.append(name)
                sysbench_active = name
            elif line.startswith("CASE_END "):
                name = line.removeprefix("CASE_END ")
                if sysbench_active != name:
                    raise ValueError(f"{context}: unmatched sysbench case end {name}")
                sysbench_active = None
            elif line == "SYSBENCH_DONE":
                if sysbench_active is not None:
                    raise ValueError(f"{context}: unfinished sysbench case")
                protocol["sysbench_done"] = protocol.get("sysbench_done", 0) + 1
            elif line == "UVC_RKNN_BENCH_DONE":
                protocol["uvc_rknn_done"] = protocol.get("uvc_rknn_done", 0) + 1
            elif (
                line.startswith("model=")
                and " duration=" in line
                and " infer_every=" in line
            ):
                protocol.setdefault("uvc_rknn_configs", []).append(
                    _scan_fields(line, True, context)
                )

        if match := _match_starry(STARRY_SYSBENCH_PATTERN, line, strict):
            if strict and sysbench_active != match["case"]:
                raise ValueError(f"{context}: sysbench METRIC outside case {match['case']}")
            _record_starry_metric(scan, "sysbench", f"sysbench/{match['case']}",
                                  "events/s", match["value"], strict, context)
            if strict:
                protocol.setdefault("sysbench_metric_cases", []).append(match["case"])
        elif match := _match_starry(STARRY_BLOCK_IO_PATTERN, line, strict):
            _record_starry_metric(scan, "block-io", f"block-io/{match['case']}",
                                  "MiB/s", match["value"], strict, context)
        elif match := _match_starry(STARRY_BLOCK_RW_RESULT_PATTERN, line, strict):
            fields = _scan_fields(match["fields"], strict, context)
            case = match["case"]
            if strict:
                results = protocol.setdefault("block_rw_results", {})
                if case in results:
                    raise ValueError(f"{context}: duplicate block-rw result {case}")
                results[case] = fields
            metric_prefix = f"block-rw/{case}"
            if block_rw_profile is not None:
                metric_prefix = f"{metric_prefix}/{block_rw_profile}"
            for field, unit in STARRY_BLOCK_RW_RESULT_METRICS:
                if field in fields:
                    _record_starry_metric(scan, "block-rw", f"{metric_prefix}/{field}",
                                          unit, fields[field], strict, context)
        elif match := _match_starry(STARRY_BLOCK_RW_PATTERN, line, strict):
            fields = _scan_fields(match["fields"], strict, context)
            if "phase" in fields:
                continue
            case = match["case"]
            if strict:
                summaries = protocol.setdefault("block_rw_summaries", {})
                if case in summaries:
                    raise ValueError(f"{context}: duplicate block-rw summary {case}")
                summaries[case] = fields
            metric_prefix = f"block-rw/{case}"
            if block_rw_profile is not None:
                metric_prefix = f"{metric_prefix}/{block_rw_profile}"
            for field, unit in STARRY_BLOCK_RW_SUMMARY_METRICS:
                if field in fields:
                    _record_starry_metric(scan, "block-rw", f"{metric_prefix}/{field}",
                                          unit, fields[field], strict, context)
            if "elapsed_ms" in fields:
                _record_starry_metric(scan, "block-rw", f"{metric_prefix}/elapsed",
                                      "ms", fields["elapsed_ms"], strict, context)
        elif match := _match_starry(STARRY_COMPILE_PATTERN, line, strict):
            _record_starry_metric(scan, "compile-sim", f"compile-sim/jobs-{match['jobs']}",
                                  "us", match["value"], strict, context)
        elif match := _match_starry(STARRY_COMPILE_SPEEDUP_PATTERN, line, strict):
            _record_starry_metric(scan, "compile-sim", "compile-sim/speedup",
                                  "x1000", match["value"], strict, context)
        elif match := _match_starry(STARRY_HACKBENCH_PATTERN, line, strict):
            _record_starry_metric(scan, "hackbench",
                                  f"hackbench/{match['mode']}/cpus-{match['cpus']}",
                                  "us", match["value"], strict, context)
        elif match := _match_starry(STARRY_HACKBENCH_SPEEDUP_PATTERN, line, strict):
            _record_starry_metric(scan, "hackbench",
                                  f"hackbench/{match['mode']}/speedup",
                                  "x1000", match["value"], strict, context)
        elif match := _match_starry(STARRY_NETSTRESS_PATTERN, line, strict):
            _record_starry_metric(scan, "netstress", f"netstress/{match['case']}",
                                  "ms", match["value"], strict, context)
        elif match := _match_starry(STARRY_WAKEUP_PATTERN, line, strict):
            if strict:
                payload = _strict_json_object(match["payload"], context)
                case = payload.get("case")
                policy = payload.get("policy")
                if not isinstance(case, str) or not isinstance(policy, str):
                    raise ValueError(f"{context}: wakeup result lacks case or policy")
                seen = protocol.setdefault("wakeup_results", set())
                if (case, policy) in seen:
                    raise ValueError(f"{context}: duplicate wakeup result {(case, policy)}")
                seen.add((case, policy))
            else:
                try:
                    payload = json.loads(match["payload"])
                except json.JSONDecodeError:
                    payload = {}
                case = payload.get("case")
                policy = payload.get("policy", "default")
            if isinstance(case, str) and isinstance(policy, str):
                for field in ("p50_ns", "p95_ns", "p99_ns", "p999_ns"):
                    if field in payload:
                        _record_starry_metric(
                            scan, "wakeup", f"wakeup/{case}/{policy}/{field.removesuffix('_ns')}",
                            "ns", payload[field], strict, context)
        elif match := _match_starry(STARRY_UVC_PATTERN, line, strict):
            fields = _scan_fields(match["fields"], strict, context)
            if strict:
                protocol.setdefault("uvc_rknn_results", []).append(fields)
            for field, unit in (
                ("capture_fps", "frames/s"),
                ("infer_fps", "inferences/s"),
                ("throughput_mib_s", "MiB/s"),
                ("decode_ms_p50", "ms"),
                ("infer_ms_p50", "ms"),
            ):
                if field in fields:
                    _record_starry_metric(scan, "uvc-rknn", f"uvc-rknn/{field}",
                                          unit, fields[field], strict, context)
        elif match := _match_starry(STARRY_TENNIS_PATTERN, line, strict):
            fields = _scan_fields(match["fields"], strict, context)
            if strict:
                protocol.setdefault("tennis_bench_results", []).append(fields)
                protocol.setdefault("tennis_sequence", []).append(
                    "tennis_bench_results"
                )
            for field in (
                "decode_us_p50",
                "resize_us_p50",
                "preprocess_us_p50",
                "forward_us_p50",
                "postprocess_us_p50",
                "total_us_p50",
            ):
                if field in fields:
                    _record_starry_metric(scan, "tennis-yolo", f"tennis-yolo/{field}",
                                          "us", fields[field], strict, context)
        elif match := _match_starry(STARRY_NETWORK_PATTERN, line, strict):
            _record_starry_metric(
                scan, "network", f"network-throughput/{match['case']}/{match['direction']}",
                "Mbps", match["value"], strict, context)
        elif match := _match_starry(STARRY_UVC_FPS_PATTERN, line, strict):
            fields = _scan_fields(match["fields"], strict, context)
            for field, unit in (
                ("avg_fps", "frames/s"),
                ("avg_throughput_mib_s", "MiB/s"),
            ):
                if field in fields:
                    _record_starry_metric(scan, "uvc", f"uvc/{field}", unit,
                                          fields[field], strict, context)

    if strict and sysbench_active is not None:
        raise ValueError(f"{context}: unterminated sysbench case {sysbench_active}")
    return scan


def render_starry_benchmarks(log_text: str) -> list[dict[str, object]]:
    """Extract stable result lines emitted by Starry performance apps."""
    if _parse_starry_boundaries(log_text) is not None:
        raise ValueError("paired TG_BENCH log requires strict pair parsing")
    return _scan_starry_benchmarks(log_text)["metrics"]


def _require_starry_metrics(
    scan: dict[str, object], expected: set[str], context: str
) -> None:
    names = {metric["name"] for metric in scan["metrics"]}
    if names != expected:
        missing = sorted(expected - names)
        extra = sorted(names - expected)
        raise ValueError(f"{context}: metric mismatch missing={missing} extra={extra}")


def _validate_sysbench_segment(
    profile: str, scan: dict[str, object], context: str
) -> tuple[list[dict[str, object]], dict[str, object]]:
    expected_mode = "matrix" if profile == "sysbench" else "board"
    metrics = scan["metrics"]
    p = scan["protocol"]
    cfg = _single_starry_record(p, "sysbench_begins", context)
    affinity_line = _single_starry_record(p, "sysbench_affinity_lines", context)
    affinity = affinity_line.removeprefix("ENV affinity=")
    hashes = [
        line.removeprefix("ENV bundle_sha256=")
        for line in p.get("sysbench_hash_lines", [])
    ]
    if p.get("sysbench_done", 0) != 1:
        raise ValueError(f"{context}: incomplete sysbench run")
    fields = ("schema", "mode", "seconds", "prime", "cpus")
    _require_scan_fields(cfg, fields, context)
    if cfg["schema"] != "1" or cfg["mode"] != expected_mode:
        raise ValueError(f"{context}: unsupported sysbench protocol")
    _strict_scan_int(cfg, "seconds", context, 1)
    _strict_scan_int(cfg, "prime", context, 1)
    cpus = _strict_scan_int(cfg, "cpus", context, 1)
    if expected_mode == "matrix":
        if affinity != "unprobed" or hashes:
            raise ValueError(f"{context}: invalid matrix sysbench environment")
        bundle = ""
        cpu_list: list[str] = []
    else:
        cpu_list = affinity.split()
        if (
            len(cpu_list) != cpus
            or len(set(cpu_list)) != len(cpu_list)
            or any(not re.fullmatch(r"(?:0|[1-9][0-9]*)", cpu) for cpu in cpu_list)
            or len(hashes) != 1
            or not re.fullmatch(r"[0-9a-f]{64}", hashes[0])
        ):
            raise ValueError(f"{context}: invalid board sysbench environment")
        bundle = hashes[0]

    cases = p.get("sysbench_cases", [])
    cpu_metrics = {f"cpu-{n}" for n in (1, 2, 4, 8) if n <= cpus}
    expected_cases = cpu_metrics | {"threads", "mutex", "memory"}
    expected_metric_cases = set(cpu_metrics)
    if expected_mode == "board":
        expected_cases.update(
            f"{kind}-{cpu}"
            for cpu in cpu_list
            for kind in ("probe", "membw", "pinned")
        )
        expected_metric_cases.update(f"pinned-{cpu}" for cpu in cpu_list)
    if set(cases) != expected_cases:
        raise ValueError(f"{context}: incomplete sysbench workload")
    metric_cases = p.get("sysbench_metric_cases", [])
    if (
        len(metric_cases) != len(set(metric_cases))
        or set(metric_cases) != expected_metric_cases
    ):
        raise ValueError(f"{context}: incomplete sysbench metrics")

    _require_starry_metrics(
        scan,
        {f"sysbench/{case}" for case in expected_metric_cases},
        context,
    )
    if profile == "sysbench-board":
        for metric in metrics:
            metric["name"] = metric["name"].replace(
                "sysbench/", "sysbench-board/", 1
            )
    workload = {field: cfg[field] for field in fields}
    workload.update({
        "affinity": affinity,
        "bundle_sha256": bundle,
        "cases": tuple(cases),
    })
    return metrics, workload


def _validate_tennis_segment(
    scan: dict[str, object], context: str
) -> tuple[list[dict[str, object]], dict[str, object]]:
    metrics = scan["metrics"]
    p = scan["protocol"]
    sequence = p.get("tennis_sequence", [])
    if (
        len(sequence) < 2
        or sequence[0] != "tennis_pipelines"
        or sequence[-1] != "tennis_bench_results"
        or sequence.count("tennis_pipelines") != 1
        or sequence.count("tennis_validated") != 1
        or sequence.count("tennis_bench_results") != 1
        or sequence.index("tennis_validated") != len(sequence) - 2
    ):
        raise ValueError(f"{context}: incomplete tennis-yolo inference sequence")
    if sequence.count("tennis_warmups") > 1:
        raise ValueError(f"{context}: repeated tennis-yolo warmup")
    measurement_keys = {
        "tennis_results",
        "tennis_detections",
        "tennis_timings",
    }
    validated_index = sequence.index("tennis_validated")
    if any(key in measurement_keys for key in sequence[validated_index + 1:]):
        raise ValueError(f"{context}: inference records after validation")
    if "tennis_warmups" in sequence:
        warmup_index = sequence.index("tennis_warmups")
        first_measurement = next(
            (i for i, key in enumerate(sequence) if key in measurement_keys),
            validated_index,
        )
        if warmup_index > first_measurement:
            raise ValueError(f"{context}: warmup after measured inference")

    bench = _single_starry_record(p, "tennis_bench_results", context)
    _require_scan_fields(bench, STARRY_TENNIS_BENCH_FIELDS, context)
    pipeline = bench["pipeline"]
    if not pipeline:
        raise ValueError(f"{context}: missing tennis-yolo pipeline")
    measured_runs = _strict_scan_int(bench, "measured_runs", context, 1)
    images = _strict_scan_int(bench, "images", context, 1)
    samples = _strict_scan_int(bench, "samples", context, 1)
    if samples != measured_runs * images:
        raise ValueError(f"{context}: inconsistent tennis-yolo sample count")
    for stage in STARRY_TENNIS_STAGES:
        for stat in STARRY_TENNIS_STATS:
            _strict_scan_int(bench, f"{stage}_us_{stat}", context, 0)
    if _strict_scan_int(bench, "total_us_p50", context, 0) <= 0:
        raise ValueError(f"{context}: invalid tennis-yolo total latency")

    pipeline_config = _single_starry_record(p, "tennis_pipelines", context)
    _require_scan_fields(pipeline_config, ("mode",), context)
    mode = pipeline_config["mode"]
    if mode == "software":
        if pipeline != "software":
            raise ValueError(f"{context}: tennis-yolo pipeline mismatch")
    elif mode == "jpu":
        _require_scan_fields(pipeline_config, ("scale",), context)
        if (
            pipeline_config["scale"] not in ("full", "half", "quarter", "eighth")
            or pipeline != f"jpu-{pipeline_config['scale']}"
        ):
            raise ValueError(f"{context}: tennis-yolo pipeline mismatch")
    else:
        raise ValueError(f"{context}: unsupported tennis-yolo pipeline")

    warmups = p.get("tennis_warmups", [])
    warmup_runs = 0
    if warmups:
        _require_scan_fields(warmups[0], ("runs", "images"), context)
        warmup_runs = _strict_scan_int(warmups[0], "runs", context, 1)
        if _strict_scan_int(warmups[0], "images", context, 1) != images:
            raise ValueError(f"{context}: tennis-yolo warmup image mismatch")

    validated = _single_starry_record(p, "tennis_validated", context)
    _require_scan_fields(validated, ("images",), context)
    if _strict_scan_int(validated, "images", context, 1) != images:
        raise ValueError(f"{context}: tennis-yolo validation image mismatch")

    results = p.get("tennis_results", [])
    timings = p.get("tennis_timings", [])
    detections = p.get("tennis_detections", [])
    if len(results) != samples or len(timings) != samples:
        raise ValueError(f"{context}: incomplete tennis-yolo inference records")
    result_counts: dict[tuple[int, int], int] = {}
    image_paths: dict[int, str] = {}
    for record in results:
        _require_scan_fields(record, ("image", "path", "detections", "run"), context)
        image = _strict_scan_int(record, "image", context, 0)
        run = _strict_scan_int(record, "run", context, 1)
        detection_count = _strict_scan_int(record, "detections", context, 0)
        if image >= images or run > measured_runs:
            raise ValueError(f"{context}: tennis-yolo image result out of range")
        key = (run, image)
        if key in result_counts:
            raise ValueError(f"{context}: repeated tennis-yolo image result")
        path = record["path"]
        if not path or (image in image_paths and image_paths[image] != path):
            raise ValueError(f"{context}: inconsistent tennis-yolo image path")
        image_paths[image] = path
        result_counts[key] = detection_count
    if len(image_paths) != images:
        raise ValueError(f"{context}: incomplete tennis-yolo images")

    timing_keys = set()
    for record in timings:
        _require_scan_fields(
            record,
            (
                "image",
                "pipeline",
                "preprocess_us",
                "forward_us",
                "postprocess_us",
                "total_us",
                "run",
                "decode_us",
                "resize_us",
            ),
            context,
        )
        image = _strict_scan_int(record, "image", context, 0)
        run = _strict_scan_int(record, "run", context, 1)
        if image >= images or run > measured_runs:
            raise ValueError(f"{context}: tennis-yolo timing out of range")
        key = (run, image)
        if key in timing_keys or record["pipeline"] != pipeline:
            raise ValueError(f"{context}: invalid tennis-yolo timing record")
        for name in (
            "decode_us",
            "resize_us",
            "preprocess_us",
            "forward_us",
            "postprocess_us",
            "total_us",
        ):
            _strict_scan_int(record, name, context, 0)
        timing_keys.add(key)
    if timing_keys != set(result_counts):
        raise ValueError(f"{context}: tennis-yolo timing set mismatch")

    observed_detections: dict[tuple[int, int], int] = {}
    for record in detections:
        _require_scan_fields(
            record,
            (
                "image",
                "cls",
                "class",
                "score_q10000",
                "confidence_percent",
                "left",
                "top",
                "right",
                "bottom",
                "run",
            ),
            context,
        )
        image = _strict_scan_int(record, "image", context, 0)
        run = _strict_scan_int(record, "run", context, 1)
        key = (run, image)
        if key not in result_counts:
            raise ValueError(f"{context}: tennis-yolo detection without result")
        observed_detections[key] = observed_detections.get(key, 0) + 1
    for key, expected_count in result_counts.items():
        if observed_detections.get(key, 0) != expected_count:
            raise ValueError(f"{context}: tennis-yolo detection count mismatch")
    if not any(result_counts.values()):
        raise ValueError(f"{context}: tennis-yolo produced no detections")

    _require_starry_metrics(
        scan,
        {
            f"tennis-yolo/{stage}_us_p50"
            for stage in STARRY_TENNIS_STAGES
        },
        context,
    )
    workload = {
        "pipeline": pipeline,
        "measured_runs": measured_runs,
        "images": images,
        "samples": samples,
        "warmup_runs": warmup_runs,
        "image_paths": tuple(image_paths[i] for i in sorted(image_paths)),
    }
    return metrics, workload


def _validate_starry_segment(
    profile: str, scan: dict[str, object], context: str
) -> tuple[list[dict[str, object]], dict[str, object]]:
    if scan["failures"]:
        raise ValueError(f"{context}: benchmark failure marker: {scan['failures'][0]}")
    scan_profile = "sysbench" if profile == "sysbench-board" else profile
    if scan["profiles"] != {scan_profile}:
        raise ValueError(
            f"{context}: unexpected benchmark result profiles {sorted(scan['profiles'])}"
        )
    metrics = scan["metrics"]
    if not metrics:
        raise ValueError(f"{context}: no benchmark metrics")
    p = scan["protocol"]

    if profile == "block-io":
        cfg = _single_starry_record(p, "block_io_configs", context)
        fields = ("rounds", "bytes", "block_bytes", "fsync", "io_model",
                  "write_scope", "cache_drop", "verification", "coherence")
        _require_scan_fields(cfg, fields, context)
        if cfg["fsync"] not in ("0", "1"):
            raise ValueError(f"{context}: invalid block-io fsync setting")
        ops = ("write", "fsync", "read", "coherence-rewrite", "coherence-read")
        expected = {
            f"block-io/{op}" for op in ops if op != "fsync" or cfg["fsync"] == "1"
        }
        _require_starry_metrics(scan, expected, context)
        return metrics, {field: cfg[field] for field in fields}

    if profile == "compile-sim":
        cfg = _single_starry_record(p, "compile_configs", context)
        fields = ("execution", "leaves", "nodes", "source_bytes", "work_bytes",
                  "passes", "output_bytes", "rounds", "expected_cpus")
        _require_scan_fields(cfg, fields, context)
        if cfg["execution"] != "benchmark":
            raise ValueError(f"{context}: compile-sim is not in benchmark mode")
        workload = {field: cfg[field] for field in fields}
        topo = _single_starry_record(p, "compile_topologies", context)
        topo_fields = ("online", "allowed", "mask")
        _require_scan_fields(topo, topo_fields, context)
        workload["topology"] = {field: topo[field] for field in topo_fields}
        _require_starry_metrics(
            scan,
            {"compile-sim/jobs-1", "compile-sim/jobs-4", "compile-sim/speedup"},
            context,
        )
        return metrics, workload

    if profile == "hackbench":
        cfg = _single_starry_record(p, "hackbench_configs", context)
        fields = ("execution", "groups", "loops", "rounds", "expected_cpus")
        _require_scan_fields(cfg, fields, context)
        if cfg["execution"] != "benchmark":
            raise ValueError(f"{context}: hackbench is not in benchmark mode")
        expected_cpus = _strict_scan_int(cfg, "expected_cpus", context, 2)
        expected = {
            f"hackbench/{mode}/{suffix}"
            for mode in ("process", "thread")
            for suffix in ("cpus-1", f"cpus-{expected_cpus}", "speedup")
        }
        _require_starry_metrics(scan, expected, context)
        workload = {field: cfg[field] for field in fields}
        workload["expected_cpus"] = expected_cpus
        return metrics, workload

    if profile == "netstress":
        env = _single_starry_record(p, "netstress_envs", context)
        fields = ("mode", "topology", "requests_per_client", "rounds")
        _require_scan_fields(env, fields, context)
        if env["mode"] != "bench" or env["topology"] != "loopback":
            raise ValueError(f"{context}: unexpected netstress execution mode")
        for name in ("requests_per_client", "rounds"):
            _strict_scan_int(env, name, context, 1)
        _require_starry_metrics(
            scan, {f"netstress/{case}" for case in STARRY_NETSTRESS_CASES}, context
        )
        workload = {field: env[field] for field in fields}
        workload["cases"] = STARRY_NETSTRESS_CASES
        return metrics, workload

    if profile == "wakeup":
        meta = _single_starry_record(p, "wakeup_metadata", context)
        fields = ("clock", "clock_read", "sender_cpu", "receiver_cpu", "warmup",
                  "handoff_samples", "timer_samples", "timer_period_ns",
                  "park_settle_ns", "fifo_priority")
        _require_scan_fields(meta, fields, context)
        expected = {
            f"wakeup/{case}/{policy}/{field.removesuffix('_ns')}"
            for policy in STARRY_WAKEUP_POLICIES
            for case in STARRY_WAKEUP_CASES
            for field in ("p50_ns", "p95_ns", "p99_ns", "p999_ns")
        }
        _require_starry_metrics(scan, expected, context)
        return metrics, {field: meta[field] for field in fields}

    if profile in ("sysbench", "sysbench-board"):
        return _validate_sysbench_segment(profile, scan, context)

    if profile == "block-rw":
        configs = p.get("block_rw_configs", [])
        if len(configs) not in (1, 2):
            raise ValueError(f"{context}: expected one or two block-rw config records")
        cfg = configs[-1]
        fields = ("io_model", "write_scope", "fsync", "request_bytes",
                  "max_transfer_bytes", "boundary_coverage", "drop_caches")
        _require_scan_fields(cfg, fields, context)
        if (
            cfg["io_model"] != "buffered-file"
            or cfg["write_scope"] != "write-syscalls"
            or cfg["fsync"] not in ("true", "false")
            or cfg["drop_caches"] not in ("true", "false")
            or cfg["boundary_coverage"] not in ("full", "partial")
        ):
            raise ValueError(f"{context}: unsupported block-rw configuration")
        _strict_scan_int(cfg, "max_transfer_bytes", context, 1)
        if cfg["request_bytes"] != "none":
            _strict_scan_int(cfg, "request_bytes", context, 1)
        sequential = ["sector", "page"]
        if cfg["boundary_coverage"] == "full":
            sequential.extend(("hardware-max", "planner-split"))
        summaries = p.get("block_rw_summaries", {})
        results = p.get("block_rw_results", {})
        if set(summaries) != set(sequential + ["multitask"]) or set(results) != set(sequential):
            raise ValueError(f"{context}: incomplete block-rw result set")
        workload = {field: cfg[field] for field in fields}
        if "boundary" in cfg:
            workload["boundary"] = cfg["boundary"]
        result_fields = tuple(field for field, _unit in STARRY_BLOCK_RW_RESULT_METRICS)
        for case in sequential:
            summary, result = summaries[case], results[case]
            _require_scan_fields(summary, ("verify", "io_size", "bytes"), context)
            if summary["verify"] != "ok":
                raise ValueError(f"{context}: block-rw {case} verification failed")
            _require_scan_fields(result, ("io_size", "bytes", *result_fields), context)
            for name in ("io_size", "bytes"):
                _strict_scan_int(summary, name, context, 1)
                _strict_scan_int(result, name, context, 1)
                if summary[name] != result[name]:
                    raise ValueError(
                        f"{context}: block-rw protocols disagree for {case}: {name}"
                    )
                workload[f"{case}.{name}"] = result[name]
        multitask = summaries["multitask"]
        _require_scan_fields(
            multitask,
            ("verify", "tasks", "io_size", "bytes_per_task", "elapsed_ms", "fsync"),
            context,
        )
        if multitask["verify"] != "ok" or multitask["fsync"] != cfg["fsync"]:
            raise ValueError(f"{context}: invalid block-rw multitask result")
        for name in ("tasks", "io_size", "bytes_per_task"):
            _strict_scan_int(multitask, name, context, 1)
        workload["tasks"] = multitask["tasks"]
        workload["multitask_io_size"] = multitask["io_size"]
        workload["multitask_bytes_per_task"] = multitask["bytes_per_task"]
        done = _single_starry_record(p, "block_rw_done", context)
        _require_scan_fields(done, ("cases", "status"), context)
        if done["status"] != "ok":
            raise ValueError(f"{context}: block-rw completion status is not ok")
        if _strict_scan_int(done, "cases", context, 1) != len(sequential) + 1:
            raise ValueError(f"{context}: incomplete block-rw completion record")
        profile_suffix = _block_rw_profile_fields(cfg)
        suffix = "" if profile_suffix is None else f"/{profile_suffix}"
        expected_names = {f"block-rw/multitask{suffix}/elapsed"}
        summary_fields = tuple(
            field for field, _unit in STARRY_BLOCK_RW_SUMMARY_METRICS
        )
        for case in sequential:
            expected_names.update(
                f"block-rw/{case}{suffix}/{field}"
                for field in summary_fields + result_fields
            )
        _require_starry_metrics(scan, expected_names, context)
        return metrics, workload

    if profile == "network":
        profile_line = _single_starry_record(p, "network_profiles", context)
        isolation_line = _single_starry_record(p, "network_isolations", context)
        profile_match = re.fullmatch(
            r"Profile:\s+(?P<duration>\d+)\s+seconds,\s+128K upload blocks,\s+"
            r"(?P<rounds>\d+)\s+rounds",
            profile_line,
        )
        isolation_match = re.fullmatch(
            r"Isolation:\s+(?P<cooldown>\d+)-second cooldown after every round",
            isolation_line,
        )
        if profile_match is None or isolation_match is None:
            raise ValueError(f"{context}: invalid network workload profile")
        expected = {
            f"network-throughput/{case}/{direction}"
            for case, direction in STARRY_NETWORK_CASES
        }
        _require_starry_metrics(scan, expected, context)
        return metrics, {
            "profile": profile_line,
            "isolation": isolation_line,
            "cases": STARRY_NETWORK_CASES,
        }

    if profile == "uvc":
        mode = _single_starry_record(p, "uvc_selected", context)
        _single_starry_record(p, "uvc_done", context)
        lifecycle = _single_starry_record(p, "uvc_lifecycle", context)
        fields = ("format", "size", "fps", "interval")
        _require_scan_fields(mode, fields, context)
        if not re.fullmatch(r"\d+x\d+", mode["size"]):
            raise ValueError(f"{context}: invalid uvc frame size")
        for name in ("fps", "interval"):
            _strict_scan_int(mode, name, context, 1)
        workload = {field: mode[field] for field in fields}
        _strict_scan_int(lifecycle, "rounds", context, 1)
        workload["restart_rounds"] = lifecycle["rounds"]
        _require_starry_metrics(
            scan, {"uvc/avg_fps", "uvc/avg_throughput_mib_s"}, context
        )
        return metrics, workload

    if profile == "uvc-rknn":
        if p.get("uvc_rknn_done", 0) != 1:
            raise ValueError(f"{context}: incomplete uvc-rknn run")
        configs = p.get("uvc_rknn_configs", [])
        configs = [cfg for cfg in configs if cfg.get("validate_list") == "none"] or configs
        results = p.get("uvc_rknn_results", [])
        if len(configs) != 1 or len(results) != 1:
            raise ValueError(f"{context}: incomplete uvc-rknn result protocol")
        cfg = configs[0]
        fields = ("size", "fps", "duration", "infer_every", "report_interval",
                  "min_confidence", "core_mask", "profile")
        _require_scan_fields(cfg, fields, context)
        if not re.fullmatch(r"\d+x\d+", cfg["size"]):
            raise ValueError(f"{context}: invalid uvc-rknn frame size")
        for name in ("fps", "duration", "infer_every", "report_interval"):
            _strict_scan_int(cfg, name, context, 1)
        _strict_scan_int(cfg, "min_confidence", context)
        _strict_scan_int(cfg, "profile", context)
        _require_starry_metrics(
            scan,
            {"uvc-rknn/capture_fps", "uvc-rknn/infer_fps",
             "uvc-rknn/throughput_mib_s", "uvc-rknn/decode_ms_p50",
             "uvc-rknn/infer_ms_p50"},
            context,
        )
        return metrics, {field: cfg[field] for field in fields}

    if profile == "tennis-yolo":
        return _validate_tennis_segment(scan, context)

    raise ValueError(f"{context}: unsupported Starry benchmark profile {profile}")


def _parse_starry_boundaries(
    log_text: str,
) -> tuple[list[str], list[str], str] | None:
    lines = [strip_line_prefixes(line) for line in log_text.splitlines()]
    markers: list[tuple[int, str, str, str]] = []
    for index, line in enumerate(lines):
        if TG_BENCH_BOUNDARY_CANDIDATE_PATTERN.match(line) is None:
            continue
        match = TG_BENCH_PATTERN.fullmatch(line)
        if match is None:
            raise ValueError(f"malformed performance boundary marker: {line}")
        markers.append((index, match["phase"], match["os"], match["case"]))
    if not markers:
        return None
    expected_order = (
        ("BEGIN", "linux"),
        ("END", "linux"),
        ("BEGIN", "starry"),
        ("END", "starry"),
    )
    if len(markers) != len(expected_order):
        raise ValueError(
            "expected exactly one complete Linux pair followed by one complete Starry pair"
        )
    observed = tuple((phase, os_name) for _index, phase, os_name, _case in markers)
    if observed != expected_order:
        raise ValueError(
            "performance boundary markers must be ordered linux then starry"
        )
    cases = {case for _index, _phase, _os_name, case in markers}
    if len(cases) != 1:
        raise ValueError("performance boundary markers use different cases")
    return (
        lines[markers[0][0] + 1:markers[1][0]],
        lines[markers[2][0] + 1:markers[3][0]],
        cases.pop(),
    )


def _split_starry_segments(
    log_text: str, expected_case: str
) -> tuple[list[str], list[str]]:
    parsed = _parse_starry_boundaries(log_text)
    if parsed is None:
        raise ValueError(
            "expected exactly one complete Linux pair followed by one complete Starry pair"
        )
    linux_lines, starry_lines, observed_case = parsed
    if observed_case != expected_case:
        raise ValueError(
            f"performance case mismatch: expected {expected_case!r}"
        )
    return linux_lines, starry_lines


def _parse_starry_pair_spec(
    spec: tuple[str, str],
    log_text: str,
    boundaries: tuple[list[str], list[str], str] | None = None,
) -> dict[str, object]:
    expected_case, profile = spec
    if boundaries is None:
        linux_lines, starry_lines = _split_starry_segments(log_text, expected_case)
    else:
        linux_lines, starry_lines, observed_case = boundaries
        if observed_case != expected_case:
            raise ValueError(
                f"performance case mismatch: expected {expected_case!r}"
            )
    linux_scan = _scan_starry_benchmarks(
        "\n".join(linux_lines), strict=True, context=f"Linux {expected_case}"
    )
    starry_scan = _scan_starry_benchmarks(
        "\n".join(starry_lines), strict=True, context=f"StarryOS {expected_case}"
    )
    linux_metrics, linux_workload = _validate_starry_segment(
        profile, linux_scan, f"Linux {expected_case}"
    )
    starry_metrics, starry_workload = _validate_starry_segment(
        profile, starry_scan, f"StarryOS {expected_case}"
    )
    if linux_workload != starry_workload:
        keys = sorted(set(linux_workload) | set(starry_workload))
        differences = [
            f"{key}: linux={linux_workload.get(key)!r} starry={starry_workload.get(key)!r}"
            for key in keys
            if linux_workload.get(key) != starry_workload.get(key)
        ]
        raise ValueError(
            f"Linux and StarryOS benchmark workloads differ: {'; '.join(differences)}"
        )
    linux_by_name = {metric["name"]: metric for metric in linux_metrics}
    starry_by_name = {metric["name"]: metric for metric in starry_metrics}
    if set(linux_by_name) != set(starry_by_name):
        raise ValueError("Linux and StarryOS benchmark metric sets differ")
    aligned_linux = []
    for starry_metric in starry_metrics:
        linux_metric = linux_by_name[starry_metric["name"]]
        if linux_metric["unit"] != starry_metric["unit"]:
            raise ValueError(
                f"Linux and StarryOS units differ for {starry_metric['name']}"
            )
        aligned_linux.append(linux_metric)
    return {
        "case": expected_case,
        "starry": starry_metrics,
        "linux": aligned_linux,
    }


def _parse_formal_starry_pair(
    check_id: str, log_text: str
) -> dict[str, object] | None:
    if check_id.startswith("starry-performance-"):
        spec = STARRY_PAIRED_CHECKS.get(check_id)
        if spec is None:
            raise ValueError(f"unsupported formal Starry performance check: {check_id}")
        return _parse_starry_pair_spec(spec, log_text)

    boundaries = _parse_starry_boundaries(log_text)
    if boundaries is None:
        return None
    if check_id:
        raise ValueError(
            f"performance boundary log requires a registered paired check id: {check_id}"
        )
    case = boundaries[2]
    specs = [spec for spec in STARRY_PAIRED_CHECKS.values() if spec[0] == case]
    if not specs:
        raise ValueError(f"unsupported paired Starry benchmark case: {case}")
    successes = []
    failures = []
    for spec in specs:
        try:
            successes.append(_parse_starry_pair_spec(spec, log_text, boundaries))
        except ValueError as error:
            failures.append(error)
    if len(successes) == 1:
        return successes[0]
    if len(successes) > 1:
        raise ValueError(f"ambiguous paired Starry benchmark case: {case}")
    raise failures[0]


def _validate_axtest_completion(
    case: dict[str, str] | None,
    case_position: int | None,
    summary: dict[str, str] | None,
    summary_position: int | None,
    suite_position: int | None,
    expected_module: str,
    expected_name: str,
    context: str,
) -> None:
    if case is None or summary is None or suite_position is None:
        raise ValueError(f"{context}: incomplete AXTEST completion")
    _require_scan_fields(case, ("status", "module", "name"), context)
    if (
        case["status"] != "pass"
        or case["module"] != expected_module
        or case["name"] != expected_name
    ):
        raise ValueError(f"{context}: unexpected AXTEST case result")
    _require_scan_fields(summary, ("pass", "fail", "skip", "total"), context)
    counts = tuple(
        _strict_scan_int(summary, key, context, 0)
        for key in ("pass", "fail", "skip", "total")
    )
    if counts != (1, 0, 0, 1):
        raise ValueError(f"{context}: unsuccessful AXTEST summary")
    if case_position is None or summary_position is None:
        raise ValueError(f"{context}: incomplete AXTEST completion")
    if not (case_position < summary_position < suite_position):
        raise ValueError(f"{context}: out-of-order AXTEST completion")


def _validate_vcpu_metrics(
    samples: list[dict[str, str]],
    results: list[dict[str, str]],
    load_ready: dict[str, str] | None,
    done: dict[str, str] | None,
    context: str,
) -> None:
    if load_ready is None:
        raise ValueError(f"{context}: missing VCPU_PERF_LOAD_READY record")
    _require_scan_fields(load_ready, ("cpu",), context)
    if _strict_scan_int(load_ready, "cpu", context, 0) != 0:
        raise ValueError(f"{context}: unexpected host load CPU")

    if done is None:
        raise ValueError(f"{context}: missing VCPU_PERF_DONE record")
    _require_scan_fields(done, ("windows",), context)
    if _strict_scan_int(done, "windows", context, 1) != VCPU_PERF_WINDOWS:
        raise ValueError(f"{context}: unexpected VCPU_PERF_DONE window count")

    if len(samples) != VCPU_PERF_SAMPLES:
        raise ValueError(f"{context}: incomplete or repeated VCPU_PERF_SAMPLE")
    for expected_index, sample in enumerate(samples):
        _require_scan_fields(
            sample,
            ("index", "blocks", "elapsed_ns", "timer_wakes", "checksum"),
            context,
        )
        if _strict_scan_int(sample, "index", context, 0) != expected_index:
            raise ValueError(f"{context}: out-of-order VCPU_PERF_SAMPLE")
        _strict_scan_int(sample, "blocks", context, 1)
        _strict_scan_int(sample, "elapsed_ns", context, 1)
        _strict_scan_int(sample, "timer_wakes", context, 0)
        _strict_scan_int(sample, "checksum", context, 0)

    if len(results) != 1:
        raise ValueError(f"{context}: expected exactly one VCPU_PERF_RESULT record")
    result = results[0]
    _require_scan_fields(
        result, ("blocks_per_second", "baseline", "threshold", "samples"), context
    )
    for name in ("blocks_per_second", "baseline", "threshold"):
        _strict_positive_number(result[name], f"{context} {name}")
    raw_samples = result["samples"]
    if not (raw_samples.startswith("[") and raw_samples.endswith("]")):
        raise ValueError(f"{context}: invalid VCPU_PERF_RESULT samples")
    sample_values = raw_samples[1:-1].split(",")
    if len(sample_values) != VCPU_PERF_WINDOWS:
        raise ValueError(f"{context}: incomplete VCPU_PERF_RESULT samples")
    for value in sample_values:
        token = value.strip()
        if not token:
            raise ValueError(f"{context}: invalid VCPU_PERF_RESULT sample")
        _strict_positive_number(token, f"{context} samples")


def _validate_task_switch_metrics(
    groups: list[dict[str, str]],
    summary: dict[str, str] | None,
    context: str,
) -> None:
    if summary is None:
        raise ValueError(f"{context}: missing TASK_SWITCH_SUMMARY record")
    _require_scan_fields(
        summary, ("rounds", "samples_per_round", "avg_ns", "avg_cycles"), context
    )
    if _strict_scan_int(summary, "rounds", context, 1) != TASK_SWITCH_ROUNDS:
        raise ValueError(f"{context}: unexpected task-switch round count")
    for name in ("samples_per_round", "avg_ns", "avg_cycles"):
        _strict_scan_int(summary, name, context, 1)

    if len(groups) != TASK_SWITCH_ROUNDS:
        raise ValueError(f"{context}: incomplete or repeated task-switch rounds")
    for expected_index, group in enumerate(groups):
        _require_scan_fields(
            group,
            (
                "index",
                "samples_per_direction",
                "avg_cycles",
                "min_cycles",
                "max_cycles",
            ),
            context,
        )
        if _strict_scan_int(group, "index", context, 0) != expected_index:
            raise ValueError(f"{context}: out-of-order task-switch round")
        for name in (
            "samples_per_direction",
            "avg_cycles",
        ):
            _strict_scan_int(group, name, context, 1)
        min_cycles = _strict_scan_int(group, "min_cycles", context, 1)
        max_cycles = _strict_scan_int(group, "max_cycles", context, 1)
        if min_cycles > max_cycles:
            raise ValueError(f"{context}: invalid task-switch cycle range")


def _validate_formal_axvisor_contract(
    check_id: str,
    log_text: str,
    component_metrics,
    axvisor_results,
    starry_metrics,
    runtime_metrics,
) -> str:
    spec = FORMAL_AXVISOR_CHECKS.get(check_id)
    if spec is None:
        return "task-switch"
    profile, expected_module, expected_name = spec
    context = f"formal AxVisor {profile}"
    (
        vcpu_samples,
        vcpu_results,
        ivshmem_cases,
        ivshmem_results,
        task_switch_groups,
        ivshmem_latency,
    ) = axvisor_results
    if (
        component_metrics
        or starry_metrics
        or runtime_metrics
        or ivshmem_cases
        or ivshmem_results
        or ivshmem_latency
    ):
        raise ValueError(f"{context}: mixed performance results")

    case = summary = task_summary = vcpu_load_ready = vcpu_done = None
    case_position = summary_position = suite_position = None
    profile_position = task_summary_position = None
    vcpu_load_position = vcpu_done_position = vcpu_result_position = None
    vcpu_pass_position = None
    vcpu_sample_positions: list[int] = []
    group_positions: list[int] = []
    bencher_end_positions: list[int] = []

    for index, raw_line in enumerate(log_text.splitlines()):
        line = strip_line_prefixes(raw_line)
        if FORMAL_AXVISOR_FAILURE_PATTERN.search(line):
            raise ValueError(f"{context}: benchmark failure marker: {line}")
        if line.startswith("AXTEST_CASE "):
            if case is not None:
                raise ValueError(f"{context}: repeated AXTEST_CASE record")
            case = _scan_fields(line.removeprefix("AXTEST_CASE "), True, context)
            case_position = index
        elif line.startswith("AXTEST_SUMMARY "):
            if summary is not None:
                raise ValueError(f"{context}: repeated AXTEST_SUMMARY record")
            summary = _scan_fields(
                line.removeprefix("AXTEST_SUMMARY "), True, context
            )
            summary_position = index
        elif line == "AXTEST_SUITE_OK":
            if suite_position is not None:
                raise ValueError(f"{context}: repeated AXTEST_SUITE_OK record")
            suite_position = index
        if line.startswith("VCPU_PERF_LOAD_READY "):
            if vcpu_load_ready is not None:
                raise ValueError(f"{context}: repeated VCPU_PERF_LOAD_READY record")
            vcpu_load_ready = _scan_fields(
                line.removeprefix("VCPU_PERF_LOAD_READY "), True, context
            )
            vcpu_load_position = index
        if line.startswith("VCPU_PERF_SAMPLE "):
            vcpu_sample_positions.append(index)
        if line.startswith("TASK_SWITCH_PROFILE="):
            if profile_position is not None:
                raise ValueError(f"{context}: repeated TASK_SWITCH_PROFILE record")
            if line != TASK_SWITCH_PROFILE_MARKER:
                raise ValueError(f"{context}: unsupported TASK_SWITCH_PROFILE")
            profile_position = index
        if TASK_SWITCH_PATTERN.match(line):
            group_positions.append(index)
        if line.startswith("TASK_SWITCH_SUMMARY "):
            if task_summary is not None:
                raise ValueError(f"{context}: repeated TASK_SWITCH_SUMMARY record")
            task_summary = _scan_fields(
                line.removeprefix("TASK_SWITCH_SUMMARY "), True, context
            )
            task_summary_position = index
        if line.startswith("VCPU_PERF_DONE "):
            if vcpu_done is not None:
                raise ValueError(f"{context}: repeated VCPU_PERF_DONE record")
            vcpu_done = _scan_fields(
                line.removeprefix("VCPU_PERF_DONE "), True, context
            )
            vcpu_done_position = index
        if line.startswith("VCPU_PERF_RESULT "):
            if vcpu_result_position is not None:
                raise ValueError(f"{context}: repeated VCPU_PERF_RESULT record")
            vcpu_result_position = index
        if line == "VCPU_PERF_PASS":
            if vcpu_pass_position is not None:
                raise ValueError(f"{context}: repeated VCPU_PERF_PASS record")
            vcpu_pass_position = index
        if line == "Bencher end":
            bencher_end_positions.append(index)

    _validate_axtest_completion(
        case,
        case_position,
        summary,
        summary_position,
        suite_position,
        expected_module,
        expected_name,
        context,
    )
    if profile == "vcpu-perf":
        if (
            task_switch_groups
            or profile_position is not None
            or group_positions
            or task_summary is not None
            or bencher_end_positions
        ):
            raise ValueError(f"{context}: unexpected task-switch results")
        _validate_vcpu_metrics(
            vcpu_samples, vcpu_results, vcpu_load_ready, vcpu_done, context
        )
        if (
            vcpu_load_position is None
            or vcpu_done_position is None
            or vcpu_result_position is None
            or vcpu_pass_position is None
            or case_position is None
            or len(vcpu_sample_positions) != VCPU_PERF_SAMPLES
        ):
            raise ValueError(f"{context}: incomplete VCPU_PERF sequence")
        if not (
            vcpu_load_position < vcpu_sample_positions[0]
            and vcpu_sample_positions[-1] < vcpu_done_position
            and vcpu_done_position < vcpu_result_position
            and vcpu_result_position < vcpu_pass_position
            and vcpu_pass_position < case_position
        ):
            raise ValueError(f"{context}: out-of-order VCPU_PERF sequence")
        return "task-switch"

    if (
        vcpu_samples
        or vcpu_results
        or vcpu_load_ready is not None
        or vcpu_done is not None
        or vcpu_pass_position is not None
    ):
        raise ValueError(f"{context}: unexpected vCPU benchmark results")
    if profile_position is None:
        raise ValueError(f"{context}: missing TASK_SWITCH_PROFILE=pmu")
    if (
        len(group_positions) != TASK_SWITCH_ROUNDS
        or task_summary_position is None
        or case_position is None
    ):
        raise ValueError(f"{context}: incomplete task-switch metrics")
    if len(bencher_end_positions) != 1:
        raise ValueError(f"{context}: incomplete or repeated Bencher end")
    if not (
        profile_position < group_positions[0]
        and group_positions[-1] < task_summary_position
        and task_summary_position < bencher_end_positions[0]
        and bencher_end_positions[0] < case_position
    ):
        raise ValueError(f"{context}: out-of-order task-switch sequence")
    _validate_task_switch_metrics(task_switch_groups, task_summary, context)
    return "task-switch-pmu"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Render CI performance results")
    parser.add_argument("--check-id")
    parser.add_argument("--check-name")
    parser.add_argument("--metric-family", help="Require this Starry metric family in the log")
    parser.add_argument("--log", type=Path, required=True)
    parser.add_argument("--output", type=Path)
    parser.add_argument(
        "--json-output",
        type=Path,
        help="Write github-action-benchmark metrics to this JSON file",
    )
    parser.add_argument(
        "--summary",
        action="store_true",
        help="Validate an ArceOS component benchmark log and print the terminal summary",
    )
    parser.add_argument("--mode", choices=("load", "call"), help="Required with --summary")
    args = parser.parse_args()
    if args.summary:
        if args.metric_family is not None:
            parser.error("--summary does not accept --metric-family")
        if args.mode is None:
            parser.error("--summary requires --mode load or --mode call")
        if args.check_id is not None or args.check_name is not None:
            parser.error("--summary does not accept --check-id or --check-name")
        if args.output is not None or args.json_output is not None:
            parser.error("--summary does not write report or JSON files")
    elif args.mode is not None:
        parser.error("--mode requires --summary; CI selects the mode by --check-id")
    elif args.check_id is None or args.check_name is None or args.output is None:
        parser.error("--check-id, --check-name and --output are required unless --summary is given")
    return args


def main() -> int:
    args = parse_args()
    try:
        log_text = args.log.read_text(encoding="utf-8", errors="replace")
        if args.summary:
            summary = render_component_summary(log_text, args.mode)
            if hasattr(sys.stdout, "reconfigure"):
                sys.stdout.reconfigure(encoding="utf-8")
            print(summary)
            return 0
        data = _parse_report_data(args.check_id, log_text)
        report = _render_report_from_data(data, args.check_id, args.check_name, args.metric_family)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(report, encoding="utf-8")
        # Keep the diagnostic report if the formal IVSHMEM poll check fails.
        _validate_ivshmem_publication(args.check_id, data)
        if args.json_output is not None:
            benchmarks = _render_benchmarks_from_data(data)
            args.json_output.parent.mkdir(parents=True, exist_ok=True)
            args.json_output.write_text(
                json.dumps(benchmarks, indent=2, ensure_ascii=False), encoding="utf-8"
            )
    except (OSError, ValueError) as error:
        print(f"performance report failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
