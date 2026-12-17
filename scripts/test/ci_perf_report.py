#!/usr/bin/env python3

import argparse
import json
import math
import re
import sys
from dataclasses import dataclass, replace
from pathlib import Path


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
VIRTIO_NET_SAMPLE_PATTERN = re.compile(
    r"AXVISOR_VIRTIO_NET_BENCH_SAMPLE\s+(?P<fields>.+)"
)
VIRTIO_NET_RESULT_PATTERN = re.compile(
    r"AXVISOR_VIRTIO_NET_BENCH_RESULT=(?P<status>\S+)\s*(?P<fields>.*)"
)
IPERF3_RESULT_PATTERN = re.compile(
    r"^AXVISOR_IPERF3_RESULT=(?P<status>\S+)\s*(?P<fields>.*)"
)
IPERF3_SUMMARY_PATTERN = re.compile(
    r"^AXVISOR_IPERF3_SUMMARY=(?P<status>\S+)\s*(?P<fields>.*)"
)
IPERF3_MATRIX_PATTERN = re.compile(
    r"^AXVISOR_IPERF3_MATRIX=(?P<status>\S+)(?:\s+pairs=(?P<pairs>\S+))?\s*$"
)
CPUFREQ_FIXED_PATTERN = re.compile(
    r"^AXVISOR_CPUFREQ_FIXED\s+(?P<fields>.+)$"
)
CPUFREQ_SET_PATTERN = re.compile(
    r"^AXVISOR_CPUFREQ_SET=(?P<status>\S+)\s+(?P<fields>.+)$"
)
CPUFREQ_STATUS_READBACK_PATTERN = re.compile(
    r"^AXVISOR_CPUFREQ_STATUS\s+(?P<fields>.+)$"
)
CPUFREQ_STATUS_PATTERN = re.compile(
    r"^AXVISOR_CPUFREQ_STATUS=(?P<status>\S+)\s+(?P<fields>.+)$"
)
CPUFREQ_EVIDENCE_PATTERN = re.compile(
    r"^AXVISOR_CPUFREQ_(?:FIXED|SET|STATUS)(?:\s|=)"
)
SHELL_ECHO_PATTERN = re.compile(r"^axvisor:.*(?:\$|#)\s")
CPUFREQ_RUNTIME_WARNING_PATTERNS = (
    re.compile(r"cpufreq: hardware limit refresh failed:"),
    re.compile(r"cpufreq: domain \d+ policy update failed:"),
    re.compile(
        r"cpufreq: domain .* fixed request \d+ Hz constrained to \d+ Hz by "
    ),
)
A76_CPUFREQ_DOMAINS = ("1", "2")
CPUFREQ_READBACK_SOURCE = "runtime-current-opp"
IPERF3_DEFAULT_PAIR = "linux-linux"
IPERF3_END_STATUS = "END"
IPERF3_LEGACY_GATE_STATUS = "PASS"
IPERF3_STANDARD_DURATION_SECONDS = 60
IPERF3_DURATION_TOLERANCE_SECONDS = 1.0
IPERF3_STANDARD_STREAMS = 1
IPERF3_STANDARD_CPUFREQ_HZ = 1_800_000_000
# The log contract requires at least six significant digits, which rounds by
# up to about 5e-6 relative error.
IPERF3_THROUGHPUT_RELATIVE_TOLERANCE = 1e-5
IPERF3_INTEGER_PATTERN = re.compile(r"^\d+$")
IPERF3_DECIMAL_PATTERN = re.compile(r"^\d+(?:\.\d+)?$")
IPERF3_IMPLEMENTATIONS = frozenset({"esnet-3.19.1", "arceos-compat-v1"})
VIRTIO_NET_SAMPLE_FIELDS = frozenset(
    {"direction", "index", "bits", "elapsed", "throughput"}
)
VIRTIO_NET_RESULT_FIELDS = frozenset({"direction", "avg", "bits"})
RESULT_SOURCE_FIELD = "_source"
THROUGHPUT_INPUT_UNIT_FIELD = "_throughput_input_unit"
IPERF3_MARKER_STATUS_FIELD = "_marker_status"
IPERF3_EXIT_STATUS_FIELD = "_exit_status"
VERIFIED_METRIC_FIELD = "verified"
THROUGHPUT_UNIT_PATTERN = re.compile(
    r"(?P<value>[\d.]+)(?P<unit>Kbps|Mbps|Gbps)"
)
STARRY_SYSBENCH_PATTERN = re.compile(
    r"METRIC\s+(?P<case>\S+)\s+events_per_second\s+(?P<value>[-+]?\d+(?:\.\d+)?)"
)
STARRY_BLOCK_IO_PATTERN = re.compile(
    r"BLOCK_BENCH_RESULT\s+op=(?P<case>\S+).*?mib_s=(?P<value>[-+]?\d+(?:\.\d+)?)"
)
STARRY_BLOCK_RW_PATTERN = re.compile(
    r"block-rw-bench:\s+case=(?P<case>\S+)(?P<fields>.*)"
)
STARRY_BLOCK_RW_CONFIG_PATTERN = re.compile(
    r"block-rw-bench:\s+io_model=\S+\s+write_scope=\S+\s+"
    r"fsync=(?P<fsync>\S+)\s+request_bytes=(?P<request_bytes>\S+)\s+"
    r"max_transfer_bytes=(?P<max_transfer_bytes>\S+)\s+"
    r"boundary_coverage=(?P<boundary_coverage>\S+)\s+"
)
STARRY_COMPILE_PATTERN = re.compile(
    r"COMPILE_SIM_RESULT\s+jobs=(?P<jobs>\d+).*?median_us=(?P<value>\d+)"
)
STARRY_COMPILE_SPEEDUP_PATTERN = re.compile(
    r"COMPILE_SIM_SPEEDUP\s+.*?speedup_milli=(?P<value>\d+)"
)
STARRY_HACKBENCH_PATTERN = re.compile(
    r"LTP_HACKBENCH_RESULT\s+mode=(?P<mode>\S+)\s+cpus=(?P<cpus>\d+).*?median_us=(?P<value>\d+)"
)
STARRY_HACKBENCH_SPEEDUP_PATTERN = re.compile(
    r"LTP_HACKBENCH_SPEEDUP\s+mode=(?P<mode>\S+).*?speedup_milli=(?P<value>\d+)"
)
STARRY_NETSTRESS_PATTERN = re.compile(
    r"LTP_NETSTRESS_RESULT\s+case=(?P<case>\S+)\s+median_ms=(?P<value>[-+]?\d+(?:\.\d+)?)"
)
STARRY_WAKEUP_PATTERN = re.compile(
    r"WAKEUP_LATENCY_RESULT\s+(?P<payload>\{.*\})"
)
STARRY_UVC_PATTERN = re.compile(
    r"UVC_RKNN_BENCH_RESULT\s+(?P<fields>.*)"
)
STARRY_TENNIS_PATTERN = re.compile(
    r"AKARS_TENNIS_BENCH_RESULT\s+(?P<fields>.*)"
)
STARRY_NETWORK_PATTERN = re.compile(
    r"STARRY_NETWORK_BENCH_RESULT\s+case=(?P<case>\S+)\s+direction=(?P<direction>\S+)\s+median_mbps=(?P<value>[-+]?\d+(?:\.\d+)?)"
)
STARRY_UVC_FPS_PATTERN = re.compile(r"uvc-fps:\s+done\s+(?P<fields>.*)")
FIELD_PATTERN = re.compile(r"(?P<key>[A-Za-z_][A-Za-z0-9_]*)=(?P<value>\[[^\]]*\]|\S+)")

VM_LINE_PREFIX_PATTERN = re.compile(r"^\[VM \d+\] ")
LINE_PREFIXES = ("[test_output] ",)
BOARD_ID_PATTERN = re.compile(r"^\s*board_id:\s*(?P<board_id>\S+)\s*$")


@dataclass(frozen=True)
class Iperf3MatrixRequirements:
    """Expectations applied to a verified single-round iperf3 matrix."""

    expected_pairs: int | None = None
    expected_pair_order: tuple[str, ...] = ()
    expected_duration_seconds: int | None = IPERF3_STANDARD_DURATION_SECONDS
    duration_tolerance_seconds: float = IPERF3_DURATION_TOLERANCE_SECONDS
    expected_streams: int | None = IPERF3_STANDARD_STREAMS
    expected_cpufreq_hz: int | None = IPERF3_STANDARD_CPUFREQ_HZ
    expected_cpufreq_domains: tuple[str, ...] = A76_CPUFREQ_DOMAINS


@dataclass
class _Iperf3ResultObservation:
    line: int
    fields: dict[str, str]
    duplicates: list[str]
    has_explicit_throughput_gbps: bool


@dataclass
class _Iperf3SummaryObservation:
    line: int
    status: str
    fields: dict[str, str]
    duplicates: list[str]


@dataclass
class _Iperf3GateObservation:
    line: int
    status: str
    pairs: tuple[str, ...]


@dataclass
class _Iperf3MatrixEvidence:
    results: dict[str, dict[str, list[_Iperf3ResultObservation]]]
    unclassified_results: list[_Iperf3ResultObservation]
    summaries: dict[str, list[_Iperf3SummaryObservation]]
    gates: list[_Iperf3GateObservation]
    result_lines: list[int]
    summary_lines: list[int]
    cpufreq_events: list[dict[str, str | int]]
    cpufreq_warning_lines: list[int]
    saw_cpufreq: bool


@dataclass
class Iperf3MatrixAnalysis:
    """Result of validating one iperf3 matrix log."""

    applicable: bool
    legacy: bool
    verified: bool
    rows: list[dict[str, str]]
    problems: list[str]
    nominal_hz: str | None
    verified_results: list[dict[str, str]]


COLUMN_ORDER = (
    "status",
    "pair",
    "direction",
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
    "throughput_gbps",
    "median_mbps",
    "baseline",
    "threshold",
    "samples",
    "mode",
    "rounds",
    "cases",
    "testTime",
    "bytes",
    "chunks",
    "sent_bytes",
    "received_bytes",
    "verified_chunks",
)


def parse_fields(text: str) -> dict[str, str]:
    return {match.group("key"): match.group("value") for match in FIELD_PATTERN.finditer(text)}


def _parse_fields_with_duplicates(
    text: str,
) -> tuple[dict[str, str], list[str]]:
    fields: dict[str, str] = {}
    duplicates: list[str] = []
    for match in FIELD_PATTERN.finditer(text):
        key = match.group("key")
        if key in fields:
            if key not in duplicates:
                duplicates.append(key)
            continue
        fields[key] = match.group("value")
    return fields, duplicates


def normalize_iperf3_throughput(fields: dict[str, str]) -> None:
    """Normalize legacy Mbps results at the iperf3 parsing boundary."""
    legacy_mbps = fields.pop("throughput_mbps", None)
    if "throughput_gbps" in fields or legacy_mbps is None:
        return
    try:
        mbps = float(legacy_mbps)
    except ValueError:
        return
    if mbps == mbps and mbps not in (float("inf"), float("-inf")):
        fields["throughput_gbps"] = str(mbps / 1000.0)


def _finalize_iperf3_result_fields(
    marker_status: str,
    fields: dict[str, str],
    *,
    default_pair: bool,
) -> dict[str, str]:
    fields[IPERF3_MARKER_STATUS_FIELD] = marker_status
    fields[IPERF3_EXIT_STATUS_FIELD] = fields.get("status", "")
    # Legacy markers without an exit status retain the marker verdict. An
    # explicit non-zero or FAIL status rejects the result here and in strict
    # matrix validation below.
    fields["status"] = (
        "PASS"
        if marker_status == "PASS"
        and fields[IPERF3_EXIT_STATUS_FIELD] in ("", "0")
        else "FAIL"
    )
    if default_pair:
        fields.setdefault("pair", IPERF3_DEFAULT_PAIR)
    normalize_iperf3_throughput(fields)
    return fields


def parse_iperf3_result(match: re.Match[str]) -> dict[str, str]:
    """Parse one result while keeping marker and process status separate."""
    fields = parse_fields(match.group("fields"))
    return _finalize_iperf3_result_fields(
        match.group("status"), fields, default_pair=True
    )


def _positive_integer(text: str | None) -> int | None:
    if text is None or IPERF3_INTEGER_PATTERN.fullmatch(text) is None:
        return None
    value = int(text)
    return value if value > 0 else None


def _positive_decimal(text: str | None) -> float | None:
    if text is None or IPERF3_DECIMAL_PATTERN.fullmatch(text) is None:
        return None
    value = float(text)
    if not math.isfinite(value) or value <= 0:
        return None
    return value


def _unique_problems(problems: list[str]) -> list[str]:
    return list(dict.fromkeys(problems))


def parse_throughput_gbps(text: str) -> tuple[float, str]:
    match = THROUGHPUT_UNIT_PATTERN.fullmatch(text)
    if match is None:
        raise ValueError(f"invalid throughput value {text!r}")
    value = float(match.group("value"))
    unit = match.group("unit")
    if unit == "Gbps":
        return value, unit
    if unit == "Mbps":
        return value / 1000.0, unit
    return value / 1_000_000.0, unit


def normalize_virtio_net_throughput(
    fields: dict[str, str], source_field: str
) -> None:
    """Add a Gbps display value while retaining the source unit."""
    try:
        gbps, unit = parse_throughput_gbps(fields[source_field])
    except (KeyError, ValueError):
        return
    fields["throughput_gbps"] = str(gbps)
    fields[THROUGHPUT_INPUT_UNIT_FIELD] = unit


def strip_line_prefixes(line: str) -> str:
    while True:
        previous = line
        if match := VM_LINE_PREFIX_PATTERN.match(line):
            line = line[match.end() :]
        for prefix in LINE_PREFIXES:
            line = line.removeprefix(prefix)
        if line == previous:
            break
    return line.strip()


def validate_a76_nominal(
    events: list[dict[str, str | int]],
    warning_lines: list[int],
    result_lines: list[int],
    gate_lines: list[int],
    saw_cpufreq: bool,
    *,
    expected_hz: int | None = None,
    expected_domains: tuple[str, ...] = A76_CPUFREQ_DOMAINS,
    required: bool = False,
) -> tuple[str | None, list[str]]:
    """Validate the optional A76 checkpoint from already parsed serial fields."""
    if not saw_cpufreq:
        if required:
            return None, ["A76 cpufreq evidence is missing"]
        return None, []

    problems = []
    if warning_lines:
        lines = ",".join(str(line) for line in warning_lines)
        problems.append(f"A76 cpufreq runtime warning at lines {lines}")

    normalized_domains = tuple(sorted(str(domain) for domain in expected_domains))
    by_kind = {
        kind: [event for event in events if event["kind"] == kind]
        for kind in ("set", "status", "fixed", "status_readback")
    }
    for kind, expected in {
        "set": 1,
        "status": 1,
        "fixed": len(normalized_domains),
        "status_readback": len(normalized_domains),
    }.items():
        if len(by_kind[kind]) != expected:
            problems.append(f"A76 cpufreq {kind} events are incomplete or duplicated")

    for event in by_kind["set"] + by_kind["status"]:
        marker_domains = tuple(
            sorted(str(event.get("domains", "")).split(","))
        )
        if (
            event.get("marker_status") != "PASS"
            or len(marker_domains) != len(set(marker_domains))
            or marker_domains != normalized_domains
        ):
            problems.append(
                f"A76 cpufreq {event['kind']} marker at line {event['line']} disagrees"
            )

    for kind in ("fixed", "status_readback"):
        recorded_domains = tuple(
            sorted(str(event.get("domain", "")) for event in by_kind[kind])
        )
        if recorded_domains != normalized_domains or len(recorded_domains) != len(
            set(recorded_domains)
        ):
            problems.append(f"A76 cpufreq {kind} domains disagree")

    expected_hz_text = str(expected_hz) if expected_hz is not None else None
    nominal_values = {
        str(event["nominal_hz"]) for event in events if "nominal_hz" in event
    }
    if expected_hz_text is not None:
        nominal_hz = (
            next(iter(nominal_values))
            if len(nominal_values) == 1
            else expected_hz_text
        )
        if nominal_values != {expected_hz_text}:
            problems.append(
                f"A76 cpufreq nominal values disagree with expected {expected_hz_text} Hz"
            )
    elif len(nominal_values) != 1:
        problems.append("A76 cpufreq nominal values disagree or are missing")
        nominal_hz = next(iter(nominal_values), None)
    else:
        nominal_hz = next(iter(nominal_values))

    for event in events:
        kind = event["kind"]
        if event.get("nominal_hz") != nominal_hz:
            problems.append(
                f"A76 cpufreq {kind} nominal at line {event['line']} disagrees"
            )
        if kind in ("fixed", "status_readback") and (
            event.get("readback_hz") != nominal_hz
            or event.get("readback_source") != CPUFREQ_READBACK_SOURCE
        ):
            problems.append(
                f"A76 cpufreq {kind} read-back at line {event['line']} disagrees"
            )
        if kind == "status_readback" and event.get("match") != "true":
            problems.append(
                f"A76 cpufreq status read-back at line {event['line']} did not match"
            )

    set_marker = by_kind["set"][0] if by_kind["set"] else None
    status_marker = by_kind["status"][0] if by_kind["status"] else None
    if set_marker is not None and any(
        event["line"] >= set_marker["line"] for event in by_kind["fixed"]
    ):
        problems.append("A76 cpufreq fixed read-back follows its set marker")
    if status_marker is not None and any(
        event["line"] >= status_marker["line"]
        for event in by_kind["status_readback"]
    ):
        problems.append("A76 cpufreq status read-back follows its status marker")
    if result_lines:
        first_result = min(result_lines)
        last_result = max(result_lines)
        if set_marker is not None and set_marker["line"] >= first_result:
            problems.append("A76 cpufreq set marker is not before the first result")
        if any(event["line"] >= first_result for event in by_kind["fixed"]):
            problems.append("A76 cpufreq fixed read-back is not before the first result")
        if status_marker is not None and status_marker["line"] <= last_result:
            problems.append("A76 cpufreq status marker is not after the last result")
        if any(event["line"] <= last_result for event in by_kind["status_readback"]):
            problems.append("A76 cpufreq status read-back is not after the last result")
    if gate_lines:
        first_gate = min(gate_lines)
        if status_marker is not None and status_marker["line"] >= first_gate:
            problems.append("A76 cpufreq status marker is not before the final matrix")
        if any(event["line"] >= first_gate for event in by_kind["status_readback"]):
            problems.append("A76 cpufreq status read-back is not before the final matrix")

    return nominal_hz, _unique_problems(problems)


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


def virtio_net_sample_table(samples: list[dict[str, str]]) -> str:
    headers = ["direction", "index", "bits", "elapsed", "throughput_gbps"]
    rows = [
        [
            sample["direction"],
            sample["index"],
            sample["bits"],
            sample["elapsed"],
            sample.get("throughput_gbps", ""),
        ]
        for sample in samples
    ]
    return markdown_table("ArceOS/ArceOS legacy TX/RX samples (Gbps)", headers, rows)


def virtio_net_result_table(results: list[dict[str, str]]) -> str:
    headers = ["status", "direction", "avg_gbps", "samples", "rounds", "bits"]
    rows = [
        [
            result["status"],
            result["direction"],
            result.get("throughput_gbps", ""),
            result.get("samples", ""),
            result.get("rounds", ""),
            result["bits"],
        ]
        for result in results
    ]
    return markdown_table("ArceOS/ArceOS legacy TX/RX result (Gbps)", headers, rows)


def virtio_net_iperf3_result_table(
    results: list[dict[str, str]], *, unverified: bool = False
) -> str:
    has_new_pair = any(
        result.get("pair", IPERF3_DEFAULT_PAIR) != IPERF3_DEFAULT_PAIR
        for result in results
    )
    has_evidence = any(
        "implementation" in result
        or "receiver_bytes" in result
        or "elapsed_seconds" in result
        for result in results
    )
    headers = [
        "status",
        "pair",
        "direction",
        "duration_seconds",
        "streams",
        "throughput_gbps",
        "sender",
        "receiver",
    ]
    if has_evidence:
        headers.extend(["implementation", "receiver_bytes", "elapsed_seconds"])
    rows = [
        [
            result["status"],
            result.get("pair", IPERF3_DEFAULT_PAIR),
            result["direction"],
            result.get("duration_seconds", ""),
            result.get("streams", ""),
            result.get("throughput_gbps", ""),
            result.get("sender", ""),
            result.get("receiver", ""),
        ]
        for result in results
    ]
    if has_evidence:
        for row, result in zip(rows, results):
            row.extend(
                [
                    result.get("implementation", ""),
                    result.get("receiver_bytes", ""),
                    result.get("elapsed_seconds", ""),
                ]
            )
    title = (
        "iperf3 inter-VM result by guest pair"
        if has_new_pair
        else "Linux iperf3 inter-VM result"
    )
    if unverified:
        title = f"{title}（无法复核）"
    return markdown_table(title, headers, rows)


def _collect_iperf3_matrix_evidence(log_text: str) -> _Iperf3MatrixEvidence:
    results: dict[str, dict[str, list[_Iperf3ResultObservation]]] = {}
    unclassified_results: list[_Iperf3ResultObservation] = []
    summaries: dict[str, list[_Iperf3SummaryObservation]] = {}
    gates: list[_Iperf3GateObservation] = []
    result_lines: list[int] = []
    summary_lines: list[int] = []
    cpufreq_events: list[dict[str, str | int]] = []
    cpufreq_warning_lines: list[int] = []
    saw_cpufreq = False
    for line_number, raw_line in enumerate(log_text.splitlines()):
        line = strip_line_prefixes(raw_line)
        is_shell_echo = bool(SHELL_ECHO_PATTERN.match(line))
        saw_cpufreq |= not is_shell_echo and bool(
            CPUFREQ_EVIDENCE_PATTERN.match(line)
        )
        if not is_shell_echo and (match := CPUFREQ_FIXED_PATTERN.match(line)):
            event = parse_fields(match.group("fields"))
            event.update(kind="fixed", line=line_number)
            cpufreq_events.append(event)
        elif not is_shell_echo and (match := CPUFREQ_SET_PATTERN.match(line)):
            event = parse_fields(match.group("fields"))
            event.update(
                kind="set",
                line=line_number,
                marker_status=match.group("status"),
            )
            cpufreq_events.append(event)
        elif not is_shell_echo and (
            match := CPUFREQ_STATUS_READBACK_PATTERN.match(line)
        ):
            event = parse_fields(match.group("fields"))
            event.update(kind="status_readback", line=line_number)
            cpufreq_events.append(event)
        elif not is_shell_echo and (
            match := CPUFREQ_STATUS_PATTERN.match(line)
        ):
            event = parse_fields(match.group("fields"))
            event.update(
                kind="status",
                line=line_number,
                marker_status=match.group("status"),
            )
            cpufreq_events.append(event)
        if not is_shell_echo and any(
            pattern.search(line) for pattern in CPUFREQ_RUNTIME_WARNING_PATTERNS
        ):
            cpufreq_warning_lines.append(line_number)
        if not is_shell_echo and (match := IPERF3_RESULT_PATTERN.match(line)):
            fields, duplicates = _parse_fields_with_duplicates(match.group("fields"))
            has_explicit_throughput_gbps = "throughput_gbps" in fields
            fields = _finalize_iperf3_result_fields(
                match.group("status"), fields, default_pair=False
            )
            observation = _Iperf3ResultObservation(
                line=line_number,
                fields=fields,
                duplicates=duplicates,
                has_explicit_throughput_gbps=has_explicit_throughput_gbps,
            )
            result_lines.append(line_number)
            direction = fields.get("direction")
            pair = fields.get("pair")
            if direction not in ("forward", "reverse") or not pair:
                unclassified_results.append(observation)
                continue
            results.setdefault(pair, {}).setdefault(direction, []).append(observation)
        if not is_shell_echo and (match := IPERF3_SUMMARY_PATTERN.match(line)):
            fields, duplicates = _parse_fields_with_duplicates(match.group("fields"))
            observation = _Iperf3SummaryObservation(
                line=line_number,
                status=match.group("status"),
                fields=fields,
                duplicates=duplicates,
            )
            summary_lines.append(line_number)
            pair = fields.get("pair", "")
            summaries.setdefault(pair, []).append(observation)
        if not is_shell_echo and (match := IPERF3_MATRIX_PATTERN.match(line)):
            raw_pairs = match.group("pairs")
            pairs = tuple(raw_pairs.split(",")) if raw_pairs else ()
            gates.append(
                _Iperf3GateObservation(
                    line=line_number,
                    status=match.group("status"),
                    pairs=pairs,
                )
            )
    return _Iperf3MatrixEvidence(
        results=results,
        unclassified_results=unclassified_results,
        summaries=summaries,
        gates=gates,
        result_lines=result_lines,
        summary_lines=summary_lines,
        cpufreq_events=cpufreq_events,
        cpufreq_warning_lines=cpufreq_warning_lines,
        saw_cpufreq=saw_cpufreq,
    )


def _validate_iperf3_result_observation(
    pair: str,
    direction: str,
    observation: _Iperf3ResultObservation,
    requirements: Iperf3MatrixRequirements,
) -> list[str]:
    fields = observation.fields
    label = f"pair {pair} {direction}"
    problems: list[str] = []
    if observation.duplicates:
        problems.append(
            f"{label} has duplicate fields: {','.join(observation.duplicates)}"
        )
    marker_status = fields.get(IPERF3_MARKER_STATUS_FIELD, "")
    if marker_status != "PASS":
        problems.append(
            f"{label} marker status is {marker_status or '<missing>'}"
        )
    exit_status = fields.get(IPERF3_EXIT_STATUS_FIELD, "")
    if exit_status != "0":
        problems.append(f"{label} exit status is {exit_status or '<missing>'}")

    duration = _positive_integer(fields.get("duration_seconds"))
    if duration is None:
        problems.append(f"{label} has invalid duration_seconds")
    elif (
        requirements.expected_duration_seconds is not None
        and duration != requirements.expected_duration_seconds
    ):
        problems.append(
            f"{label} duration_seconds {duration} disagrees with expected "
            f"{requirements.expected_duration_seconds}"
        )

    streams = _positive_integer(fields.get("streams"))
    if streams is None:
        problems.append(f"{label} has invalid streams")
    elif (
        requirements.expected_streams is not None
        and streams != requirements.expected_streams
    ):
        problems.append(
            f"{label} streams {streams} disagrees with expected "
            f"{requirements.expected_streams}"
        )

    elapsed = _positive_decimal(fields.get("elapsed_seconds"))
    if elapsed is None:
        problems.append(f"{label} has invalid elapsed_seconds")
    else:
        target_duration = (
            requirements.expected_duration_seconds
            if requirements.expected_duration_seconds is not None
            else duration
        )
        if (
            target_duration is not None
            and abs(elapsed - target_duration)
            > requirements.duration_tolerance_seconds + 1e-9
        ):
            problems.append(
                f"{label} elapsed_seconds {fields['elapsed_seconds']} is outside "
                f"{target_duration}±{requirements.duration_tolerance_seconds:g}s"
            )

    receiver_bytes = _positive_integer(fields.get("receiver_bytes"))
    if receiver_bytes is None:
        problems.append(f"{label} has invalid receiver_bytes")

    if not observation.has_explicit_throughput_gbps:
        problems.append(f"{label} is missing throughput_gbps")
    else:
        raw_throughput = fields.get("throughput_gbps", "")
        reported = _positive_decimal(raw_throughput)
        if reported is None:
            problems.append(f"{label} has invalid throughput_gbps")
        else:
            if receiver_bytes is not None and elapsed is not None:
                recomputed = receiver_bytes * 8.0 / elapsed / 1e9
                if not math.isfinite(recomputed) or recomputed <= 0:
                    problems.append(
                        f"{label} receiver_bytes/elapsed_seconds cannot be recomputed"
                    )
                else:
                    relative_error = abs(reported - recomputed) / recomputed
                    if relative_error > IPERF3_THROUGHPUT_RELATIVE_TOLERANCE:
                        problems.append(
                            f"{label} throughput_gbps {raw_throughput!r} disagrees "
                            "with receiver_bytes/elapsed_seconds "
                            f"(relative error {relative_error:.6g})"
                        )

    implementation = fields.get("implementation")
    if not implementation:
        problems.append(f"{label} is missing implementation")
    elif implementation not in IPERF3_IMPLEMENTATIONS:
        problems.append(
            f"{label} has unrecognized implementation {implementation!r}"
        )
    if not fields.get("sender") or not fields.get("receiver"):
        problems.append(f"{label} is missing sender or receiver")
    return problems


def _validate_iperf3_pair_roles(
    pair: str,
    forward: dict[str, str],
    reverse: dict[str, str],
) -> list[str]:
    client = forward.get("sender", "")
    server = forward.get("receiver", "")
    if not client or not server:
        return []
    problems: list[str] = []
    if not client.endswith("-client") or not server.endswith("-server"):
        problems.append(f"pair {pair} forward sender/receiver roles are inconsistent")
    if reverse.get("sender") != server or reverse.get("receiver") != client:
        problems.append(f"pair {pair} forward/reverse endpoints are inconsistent")
    pair_parts = pair.split("-")
    if len(pair_parts) == 2 and all(pair_parts):
        if (
            client != f"{pair_parts[0]}-client"
            or server != f"{pair_parts[1]}-server"
        ):
            problems.append(f"pair {pair} endpoints do not match pair roles")
    return problems


def _validate_iperf3_summary_observation(
    pair: str,
    observation: _Iperf3SummaryObservation,
    requirements: Iperf3MatrixRequirements,
    result_duration: int | None,
    result_streams: int | None,
) -> list[str]:
    fields = observation.fields
    label = f"pair {pair} summary"
    problems: list[str] = []
    if observation.duplicates:
        problems.append(
            f"{label} has duplicate fields: {','.join(observation.duplicates)}"
        )
    if observation.status != "PASS":
        problems.append(f"{label} marker status is {observation.status}")
    if fields.get("pair") != pair:
        problems.append(f"{label} pair field disagrees")
    if fields.get("mode") != "both":
        problems.append(f"{label} mode is {fields.get('mode', '<missing>')}")

    duration = _positive_integer(fields.get("duration_seconds"))
    if duration is None:
        problems.append(f"{label} has invalid duration_seconds")
    elif (
        requirements.expected_duration_seconds is not None
        and duration != requirements.expected_duration_seconds
    ):
        problems.append(
            f"{label} duration_seconds {duration} disagrees with expected "
            f"{requirements.expected_duration_seconds}"
        )
    elif result_duration is not None and duration != result_duration:
        problems.append(f"{label} duration_seconds disagrees with its results")

    streams = _positive_integer(fields.get("streams"))
    if streams is None:
        problems.append(f"{label} has invalid streams")
    elif (
        requirements.expected_streams is not None
        and streams != requirements.expected_streams
    ):
        problems.append(
            f"{label} streams {streams} disagrees with expected "
            f"{requirements.expected_streams}"
        )
    elif result_streams is not None and streams != result_streams:
        problems.append(f"{label} streams disagrees with its results")

    if (
        fields.get("forward_status") != "0"
        or fields.get("reverse_status") != "0"
    ):
        problems.append(f"{label} forward/reverse statuses are not both zero")
    return problems


def _unverified_iperf3_matrix(
    problems: list[str],
    *,
    legacy: bool = False,
) -> Iperf3MatrixAnalysis:
    return Iperf3MatrixAnalysis(
        applicable=True,
        legacy=legacy,
        verified=False,
        rows=[],
        problems=_unique_problems(problems),
        nominal_hz=None,
        verified_results=[],
    )


def _analyze_iperf3_matrix(
    log_text: str,
    requirements: Iperf3MatrixRequirements | None = None,
    *,
    require_matrix: bool,
) -> Iperf3MatrixAnalysis:
    """Build receiver rows only from one complete verified matrix run.

    Board command echoes can contain the same marker text as real output, so
    result and gate patterns are anchored after stripping known console
    prefixes. Legacy logs, missing evidence, duplicate rounds, and inconsistent
    values produce diagnostics instead of synthetic zero/PASS rows.
    """
    requirements = requirements or Iperf3MatrixRequirements()
    evidence = _collect_iperf3_matrix_evidence(log_text)

    if not evidence.gates:
        summary_count = sum(
            len(observations) for observations in evidence.summaries.values()
        )
        matrix_candidate = evidence.saw_cpufreq or summary_count > 1
        if require_matrix or matrix_candidate:
            return _unverified_iperf3_matrix(
                ["expected one final matrix END marker, found 0"]
            )
        return Iperf3MatrixAnalysis(
            applicable=False,
            legacy=False,
            verified=False,
            rows=[],
            problems=[],
            nominal_hz=None,
            verified_results=[],
        )

    if len(evidence.gates) != 1:
        return _unverified_iperf3_matrix(
            [f"expected one final matrix END marker, found {len(evidence.gates)}"],
            legacy=any(
                gate.status == IPERF3_LEGACY_GATE_STATUS for gate in evidence.gates
            ),
        )

    gate = evidence.gates[0]
    if gate.status == IPERF3_LEGACY_GATE_STATUS:
        return _unverified_iperf3_matrix(
            [
                "legacy matrix marker AXVISOR_IPERF3_MATRIX=PASS is not verifiable; "
                "expected AXVISOR_IPERF3_MATRIX=END with complete receiver evidence"
            ],
            legacy=True,
        )

    problems: list[str] = []
    if gate.status != IPERF3_END_STATUS:
        problems.append(f"final matrix marker status is {gate.status}; expected END")

    cpufreq_domains = requirements.expected_cpufreq_domains or A76_CPUFREQ_DOMAINS
    cpufreq_required = (
        requirements.expected_cpufreq_hz is not None
        or bool(requirements.expected_cpufreq_domains)
    )
    nominal_hz, cpufreq_problems = validate_a76_nominal(
        evidence.cpufreq_events,
        evidence.cpufreq_warning_lines,
        evidence.result_lines,
        [gate.line],
        evidence.saw_cpufreq,
        expected_hz=requirements.expected_cpufreq_hz,
        expected_domains=cpufreq_domains,
        required=cpufreq_required,
    )
    problems.extend(cpufreq_problems)
    if evidence.summary_lines:
        last_summary = max(evidence.summary_lines)
        if any(
            event["kind"] in ("status", "status_readback")
            and event["line"] <= last_summary
            for event in evidence.cpufreq_events
        ):
            problems.append(
                "A76 cpufreq status evidence is not after the last summary"
            )

    if not gate.pairs:
        problems.append("final matrix marker has no pairs")
    if len(gate.pairs) != len(set(gate.pairs)):
        problems.append("final matrix marker contains duplicate pairs")
    expected_pair_order = tuple(requirements.expected_pair_order)
    if expected_pair_order:
        if len(expected_pair_order) != len(set(expected_pair_order)):
            problems.append("expected iperf3 pair order contains duplicates")
        if gate.pairs != expected_pair_order:
            problems.append(
                "final matrix pairs do not match expected pair order: expected "
                f"{','.join(expected_pair_order)}, found "
                f"{','.join(gate.pairs)}"
            )
    expected_count = requirements.expected_pairs
    if expected_count is None and expected_pair_order:
        expected_count = len(expected_pair_order)
    if expected_count is not None and len(gate.pairs) != expected_count:
        problems.append(f"expected {expected_count} pairs, found {len(gate.pairs)}")

    if evidence.result_lines and gate.line < max(evidence.result_lines):
        problems.append("final matrix marker precedes a direction result")
    if evidence.summary_lines and gate.line < max(evidence.summary_lines):
        problems.append("final matrix marker precedes a summary")
    if evidence.unclassified_results:
        lines = ",".join(str(obs.line) for obs in evidence.unclassified_results)
        problems.append(
            f"iperf3 results with missing pair or invalid direction at lines {lines}"
        )
    if "" in evidence.summaries:
        problems.append("iperf3 summary is missing pair")

    gate_pair_set = set(gate.pairs)
    result_pairs = set(evidence.results)
    missing_pairs = sorted(gate_pair_set - result_pairs)
    extra_pairs = sorted(result_pairs - gate_pair_set)
    if missing_pairs:
        problems.append(f"pairs missing direction results: {','.join(missing_pairs)}")
    if extra_pairs:
        problems.append(
            f"direction results not listed by final marker: {','.join(extra_pairs)}"
        )

    summary_pairs = set(evidence.summaries) - {""}
    missing_summaries = sorted(gate_pair_set - summary_pairs)
    extra_summaries = sorted(summary_pairs - gate_pair_set)
    if missing_summaries:
        problems.append(f"pairs missing summaries: {','.join(missing_summaries)}")
    if extra_summaries:
        problems.append(
            f"summaries not listed by final marker: {','.join(extra_summaries)}"
        )

    rows: list[dict[str, str]] = []
    verified_results: list[dict[str, str]] = []
    for pair in gate.pairs:
        directions = evidence.results.get(pair, {})
        selected: dict[str, _Iperf3ResultObservation] = {}
        pair_results_complete = True
        for direction in ("forward", "reverse"):
            observations = directions.get(direction, [])
            if len(observations) != 1:
                problems.append(
                    f"pair {pair} has {len(observations)} {direction} results"
                )
                pair_results_complete = False
                continue
            observation = observations[0]
            selected[direction] = observation
            problems.extend(
                _validate_iperf3_result_observation(
                    pair, direction, observation, requirements
                )
            )

        summary_observations = evidence.summaries.get(pair, [])
        if len(summary_observations) != 1:
            problems.append(f"pair {pair} has {len(summary_observations)} summaries")
        else:
            summary_observation = summary_observations[0]
            result_duration = None
            result_streams = None
            if pair_results_complete:
                forward_fields = selected["forward"].fields
                result_duration = _positive_integer(
                    forward_fields.get("duration_seconds")
                )
                result_streams = _positive_integer(forward_fields.get("streams"))
            problems.extend(
                _validate_iperf3_summary_observation(
                    pair,
                    summary_observation,
                    requirements,
                    result_duration,
                    result_streams,
                )
            )
            if pair_results_complete and summary_observation.line <= max(
                observation.line for observation in selected.values()
            ):
                problems.append(
                    f"pair {pair} summary precedes a direction result"
                )

        if not pair_results_complete:
            continue
        forward = selected["forward"].fields
        reverse = selected["reverse"].fields
        role_problems = _validate_iperf3_pair_roles(pair, forward, reverse)
        if role_problems:
            problems.extend(role_problems)
            continue
        forward_implementation = forward.get("implementation", "")
        reverse_implementation = reverse.get("implementation", "")
        if (
            forward_implementation
            and reverse_implementation
            and forward_implementation != reverse_implementation
        ):
            problems.append(
                f"pair {pair} forward/reverse implementation disagree"
            )
            continue
        if not forward_implementation or not reverse_implementation:
            continue
        rows.append(
            {
                "pair": pair,
                "client": forward["sender"],
                "server": forward["receiver"],
                "implementation": forward_implementation,
                "forward_receiver_gbps": forward["throughput_gbps"],
                "reverse_receiver_gbps": reverse["throughput_gbps"],
            }
        )
        verified_results.extend([forward, reverse])

    if problems:
        return _unverified_iperf3_matrix(problems)
    if len(rows) != len(gate.pairs):
        return _unverified_iperf3_matrix(["incomplete matrix rows"])
    return Iperf3MatrixAnalysis(
        applicable=True,
        legacy=False,
        verified=True,
        rows=rows,
        problems=[],
        nominal_hz=nominal_hz,
        verified_results=verified_results,
    )


def analyze_iperf3_matrix(
    log_text: str,
    requirements: Iperf3MatrixRequirements | None = None,
) -> tuple[list[dict[str, str]], list[str], str | None]:
    analysis = _analyze_iperf3_matrix(
        log_text, requirements, require_matrix=True
    )
    return analysis.rows, analysis.problems, analysis.nominal_hz


def iperf3_matrix_rows(
    log_text: str,
    requirements: Iperf3MatrixRequirements | None = None,
) -> tuple[list[dict[str, str]], list[str]]:
    rows, problems, _ = analyze_iperf3_matrix(log_text, requirements)
    return rows, problems


def _verified_iperf3_matrix_table(analysis: Iperf3MatrixAnalysis) -> str:
    nominal_hz = analysis.nominal_hz
    has_implementation = any(
        row.get("implementation") for row in analysis.rows
    )
    headers = ["组合", "客户端", "服务端"]
    if has_implementation:
        headers.append("实现")
    if nominal_hz is not None:
        headers.append("A76 nominal Hz")
    headers.extend(["正向接收端 Gbps", "反向接收端 Gbps"])
    table_rows = []
    for row in analysis.rows:
        table_row = [row["pair"], row["client"], row["server"]]
        if has_implementation:
            table_row.append(row.get("implementation", ""))
        if nominal_hz is not None:
            table_row.append(nominal_hz)
        table_row.extend(
            [row["forward_receiver_gbps"], row["reverse_receiver_gbps"]]
        )
        table_rows.append(table_row)
    table = markdown_table(
        "virtio-net iperf3 接收端吞吐量（Gbps）",
        headers,
        table_rows,
    )
    notes: list[str] = []
    if nominal_hz is not None:
        notes.append(
            "A76 nominal 来自本次串口 `SET`/`STATUS` 前后复核一致的共同目标频率；"
            "`readback` 不是 PMU 实测频率。"
        )
    notes.append(
        "接收端吞吐量由本次 `receiver_bytes × 8 ÷ elapsed_seconds ÷ 10^9` "
        "重算核对；仅包含完成单轮矩阵复核的结果。"
    )
    return f"{table}\n\n" + "\n\n".join(notes)


def _unverified_iperf3_matrix_section(
    analysis: Iperf3MatrixAnalysis,
) -> str:
    if analysis.legacy:
        status = (
            "状态：无法复核（历史日志，不作为有效性能成绩；缺少完整 "
            "`receiver_bytes`/`elapsed_seconds`/`implementation` 与 "
            "`AXVISOR_IPERF3_MATRIX=END` 证据）。"
        )
    else:
        status = "状态：无法复核（矩阵校验失败，不作为有效性能成绩）。"
    lines = [
        "#### virtio-net iperf3 矩阵复核",
        "",
        status,
        "",
    ]
    problems = analysis.problems or ["missing complete matrix evidence"]
    lines.extend(f"- {problem}" for problem in problems)
    return "\n".join(lines)


def iperf3_matrix_table(
    log_text: str,
    requirements: Iperf3MatrixRequirements | None = None,
) -> str | None:
    analysis = _analyze_iperf3_matrix(
        log_text, requirements, require_matrix=True
    )
    if not analysis.verified:
        return None
    return _verified_iperf3_matrix_table(analysis)


def require_complete_iperf3_matrix(
    log_text: str,
    expected_pairs: int | None = None,
    *,
    requirements: Iperf3MatrixRequirements | None = None,
) -> list[dict[str, str]]:
    if requirements is None:
        requirements = Iperf3MatrixRequirements(expected_pairs=expected_pairs)
    elif expected_pairs is not None:
        if requirements.expected_pairs not in (None, expected_pairs):
            raise ValueError(
                f"conflicting expected pair counts: {requirements.expected_pairs} "
                f"and {expected_pairs}"
            )
        requirements = replace(requirements, expected_pairs=expected_pairs)
    analysis = _analyze_iperf3_matrix(
        log_text, requirements, require_matrix=True
    )
    if analysis.problems or not analysis.rows:
        detail = "; ".join(analysis.problems) or "no complete matrix rows"
        raise ValueError(f"incomplete iperf3 matrix result: {detail}")
    return analysis.rows


def single_board_id(log_text: str) -> str | None:
    board_ids = {
        match.group("board_id")
        for raw_line in log_text.splitlines()
        if (match := BOARD_ID_PATTERN.match(strip_line_prefixes(raw_line)))
    }
    return next(iter(board_ids)) if len(board_ids) == 1 else None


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


def render_report(
    check_id: str,
    check_name: str,
    log_text: str,
    *,
    compact_iperf3_matrix: bool = False,
    iperf3_requirements: Iperf3MatrixRequirements | None = None,
) -> str:
    (
        vcpu_samples,
        vcpu_results,
        ivshmem_cases,
        ivshmem_results,
        task_switch_groups,
        virtio_net_samples,
        virtio_net_results,
    ) = parse_log(log_text)
    starry_metrics = render_starry_benchmarks(log_text)
    roundtrip_cases = [case for case in ivshmem_cases if case.get("mode") == "roundtrip"]
    legacy_cases = [case for case in ivshmem_cases if "mode" not in case]
    legacy_virtio_net_results = [
        result
        for result in virtio_net_results
        if result.get(RESULT_SOURCE_FIELD) == "virtio-net-peer"
    ]
    iperf3_results = [
        result
        for result in virtio_net_results
        if result.get(RESULT_SOURCE_FIELD) == "iperf3"
    ]
    matrix_analysis = _analyze_iperf3_matrix(
        log_text, iperf3_requirements, require_matrix=False
    )
    if matrix_analysis.verified:
        matrix_section = _verified_iperf3_matrix_table(matrix_analysis)
    elif matrix_analysis.applicable:
        matrix_section = _unverified_iperf3_matrix_section(matrix_analysis)
    else:
        matrix_section = ""

    sections = [
        section
        for section in (
            key_value_table("Task switch cycles (per group)", task_switch_groups)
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
            key_value_table("IVSHMEM benchmark result", ivshmem_results)
            if ivshmem_results
            else "",
            markdown_table(
                "Starry benchmark metrics",
                ["name", "unit", "value"],
                [[str(item["name"]), str(item["unit"]), str(item["value"])] for item in starry_metrics],
            )
            if starry_metrics
            else "",
            virtio_net_sample_table(virtio_net_samples)
            if virtio_net_samples
            else "",
            virtio_net_result_table(legacy_virtio_net_results)
            if legacy_virtio_net_results
            else "",
            virtio_net_iperf3_result_table(
                iperf3_results,
                unverified=matrix_analysis.applicable
                and not matrix_analysis.verified,
            )
            if iperf3_results and not compact_iperf3_matrix
            else "",
            matrix_section,
        )
        if section
    ]
    if not sections:
        raise ValueError("no supported performance result lines found")

    header = [f"### {check_name}", "", f"`{check_id}`", ""]
    if compact_iperf3_matrix and (board_id := single_board_id(log_text)):
        header.extend([f"board_id: `{board_id}`", ""])
    header.extend(["\n\n".join(sections), ""])
    return "\n".join(header)


def parse_log(log_text: str) -> tuple[
    list[dict[str, str]],
    list[dict[str, str]],
    list[dict[str, str]],
    list[dict[str, str]],
    list[dict[str, str]],
    list[dict[str, str]],
    list[dict[str, str]],
]:
    vcpu_samples: list[dict[str, str]] = []
    vcpu_results: list[dict[str, str]] = []
    ivshmem_cases: list[dict[str, str]] = []
    ivshmem_results: list[dict[str, str]] = []
    task_switch_groups: list[dict[str, str]] = []
    virtio_net_samples: list[dict[str, str]] = []
    virtio_net_results: list[dict[str, str]] = []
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
        if match := IVSHMEM_RESULT_PATTERN.search(line):
            fields = {"status": match.group("status")}
            fields.update(parse_fields(match.group("fields")))
            ivshmem_results.append(fields)
            roundtrip = False
        if match := VIRTIO_NET_SAMPLE_PATTERN.search(line):
            fields = parse_fields(match.group("fields"))
            if VIRTIO_NET_SAMPLE_FIELDS.issubset(fields):
                normalize_virtio_net_throughput(fields, "throughput")
                virtio_net_samples.append(fields)
        if match := VIRTIO_NET_RESULT_PATTERN.search(line):
            fields = {"status": match.group("status")}
            fields.update(parse_fields(match.group("fields")))
            if VIRTIO_NET_RESULT_FIELDS.issubset(fields):
                normalize_virtio_net_throughput(fields, "avg")
                fields[RESULT_SOURCE_FIELD] = "virtio-net-peer"
                virtio_net_results.append(fields)
        if match := IPERF3_RESULT_PATTERN.search(line):
            fields = parse_iperf3_result(match)
            if "direction" in fields:
                fields[RESULT_SOURCE_FIELD] = "iperf3"
                virtio_net_results.append(fields)
    return (
        vcpu_samples,
        vcpu_results,
        ivshmem_cases,
        ivshmem_results,
        task_switch_groups,
        virtio_net_samples,
        virtio_net_results,
    )


def metric_datasize(datasize: str) -> str:
    return human_datasize(int(datasize)).replace(" ", "")


def parse_throughput_mbps(text: str) -> float:
    gbps, _ = parse_throughput_gbps(text)
    return gbps * 1000.0


def render_benchmarks(
    log_text: str,
    *,
    iperf3_requirements: Iperf3MatrixRequirements | None = None,
) -> list[dict[str, object]]:
    """Metrics in github-action-benchmark's customBiggerIsBetter JSON format.

    Verified iperf3 matrix metrics carry ``verified: true`` so the dashboard can
    exclude historical entries that lack complete review evidence.
    """
    (
        _,
        vcpu_results,
        ivshmem_cases,
        _,
        task_switch_groups,
        _,
        virtio_net_results,
    ) = parse_log(log_text)
    matrix_analysis = _analyze_iperf3_matrix(
        log_text, iperf3_requirements, require_matrix=False
    )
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
                "name": f"task-switch/avg_cycles/index-{group['index']}",
                "unit": "cycles",
                "value": float(group["avg_cycles"]),
            }
        )
    for result in virtio_net_results:
        if result.get("status") != "PASS" or "direction" not in result:
            continue
        if result.get(RESULT_SOURCE_FIELD) == "iperf3":
            if matrix_analysis.applicable:
                continue
            if "throughput_gbps" not in result:
                continue
            pair = result.get("pair", IPERF3_DEFAULT_PAIR)
            pair_path = "" if pair == IPERF3_DEFAULT_PAIR else f"{pair}/"
            benchmarks.append(
                {
                    "name": f"virtio-net-iperf3/{pair_path}{result['direction']}/throughput",
                    "unit": "Gbps",
                    "value": float(result["throughput_gbps"]),
                }
            )
        elif (
            result.get(RESULT_SOURCE_FIELD) == "virtio-net-peer"
            and "throughput_gbps" in result
        ):
            if result.get(THROUGHPUT_INPUT_UNIT_FIELD) == "Gbps":
                unit = "Gbps"
                value = float(result["throughput_gbps"])
            else:
                unit = "Mbps"
                value = parse_throughput_mbps(result["avg"])
            benchmarks.append(
                {
                    "name": f"virtio-net-peer/{result['direction']}/throughput",
                    "unit": unit,
                    "value": value,
                }
            )
    if matrix_analysis.applicable and matrix_analysis.verified:
        for result in matrix_analysis.verified_results:
            pair = result.get("pair", IPERF3_DEFAULT_PAIR)
            pair_path = "" if pair == IPERF3_DEFAULT_PAIR else f"{pair}/"
            benchmarks.append(
                {
                    "name": (
                        f"virtio-net-iperf3/{pair_path}"
                        f"{result['direction']}/throughput"
                    ),
                    "unit": "Gbps",
                    "value": float(result["throughput_gbps"]),
                    VERIFIED_METRIC_FIELD: True,
                }
            )
    benchmarks.extend(render_starry_benchmarks(log_text))
    return benchmarks


def _append_metric(
    metrics: list[dict[str, object]], name: str, unit: str, value: str | int | float
) -> None:
    try:
        number = float(value)
    except (TypeError, ValueError):
        return
    if not number == number or number in (float("inf"), float("-inf")):
        return
    metrics.append({"name": name, "unit": unit, "value": number})


def _block_rw_profile(line: str) -> str | None:
    match = STARRY_BLOCK_RW_CONFIG_PATTERN.search(line)
    if match is None:
        return None
    values = match.groupdict()
    if (
        values["fsync"] == "true"
        and values["request_bytes"] == "none"
        and values["boundary_coverage"] == "full"
    ):
        return None
    return (
        f"fsync-{values['fsync']}-"
        f"boundary-{values['boundary_coverage']}-"
        f"request-{values['request_bytes']}-"
        f"max-transfer-{values['max_transfer_bytes']}"
    )


def render_starry_benchmarks(log_text: str) -> list[dict[str, object]]:
    """Extract stable result lines emitted by Starry performance apps.

    The app-specific result lines deliberately remain the source of truth; the
    CI layer only maps their numeric fields into the common dashboard format.
    """
    metrics: list[dict[str, object]] = []
    block_rw_profile: str | None = None
    for raw_line in log_text.splitlines():
        line = strip_line_prefixes(raw_line)

        if profile := _block_rw_profile(line):
            block_rw_profile = profile

        if match := STARRY_SYSBENCH_PATTERN.search(line):
            _append_metric(metrics, f"sysbench/{match['case']}", "events/s", match["value"])

        if match := STARRY_BLOCK_IO_PATTERN.search(line):
            _append_metric(metrics, f"block-io/{match['case']}", "MiB/s", match["value"])

        if match := STARRY_BLOCK_RW_PATTERN.search(line):
            fields = parse_fields(match["fields"])
            case = match["case"]
            metric_prefix = f"block-rw/{case}"
            if block_rw_profile is not None:
                metric_prefix = f"{metric_prefix}/{block_rw_profile}"
            for field, unit in (("write_mib_s", "MiB/s"), ("read_mib_s", "MiB/s")):
                if field in fields:
                    _append_metric(metrics, f"{metric_prefix}/{field}", unit, fields[field])
            if "elapsed_ms" in fields:
                _append_metric(metrics, f"{metric_prefix}/elapsed", "ms", fields["elapsed_ms"])

        if match := STARRY_COMPILE_PATTERN.search(line):
            _append_metric(metrics, f"compile-sim/jobs-{match['jobs']}", "us", match["value"])
        if match := STARRY_COMPILE_SPEEDUP_PATTERN.search(line):
            _append_metric(metrics, "compile-sim/speedup", "x1000", match["value"])

        if match := STARRY_HACKBENCH_PATTERN.search(line):
            _append_metric(
                metrics,
                f"hackbench/{match['mode']}/cpus-{match['cpus']}",
                "us",
                match["value"],
            )
        if match := STARRY_HACKBENCH_SPEEDUP_PATTERN.search(line):
            _append_metric(metrics, f"hackbench/{match['mode']}/speedup", "x1000", match["value"])

        if match := STARRY_NETSTRESS_PATTERN.search(line):
            _append_metric(metrics, f"netstress/{match['case']}", "ms", match["value"])

        if match := STARRY_WAKEUP_PATTERN.search(line):
            try:
                payload = json.loads(match["payload"])
            except json.JSONDecodeError:
                payload = {}
            case = payload.get("case")
            policy = payload.get("policy", "default")
            if isinstance(case, str) and isinstance(policy, str):
                for field in ("p50_ns", "p95_ns", "p99_ns", "p999_ns"):
                    if field in payload:
                        _append_metric(
                            metrics,
                            f"wakeup/{case}/{policy}/{field.removesuffix('_ns')}",
                            "ns",
                            payload[field],
                        )

        if match := STARRY_UVC_PATTERN.search(line):
            fields = parse_fields(match["fields"])
            for field, unit in (
                ("capture_fps", "frames/s"),
                ("infer_fps", "inferences/s"),
                ("throughput_mib_s", "MiB/s"),
                ("decode_ms_p50", "ms"),
                ("infer_ms_p50", "ms"),
            ):
                if field in fields:
                    _append_metric(metrics, f"uvc-rknn/{field}", unit, fields[field])

        if match := STARRY_TENNIS_PATTERN.search(line):
            fields = parse_fields(match["fields"])
            for field in ("decode_us_p50", "resize_us_p50", "preprocess_us_p50", "forward_us_p50", "postprocess_us_p50", "total_us_p50"):
                if field in fields:
                    _append_metric(metrics, f"tennis-yolo/{field}", "us", fields[field])

        if match := STARRY_NETWORK_PATTERN.search(line):
            _append_metric(
                metrics,
                f"network-throughput/{match['case']}/{match['direction']}",
                "Mbps",
                match["value"],
            )

        if match := STARRY_UVC_FPS_PATTERN.search(line):
            fields = parse_fields(match["fields"])
            for field, unit in (("avg_fps", "frames/s"), ("avg_throughput_mib_s", "MiB/s")):
                if field in fields:
                    _append_metric(metrics, f"uvc/{field}", unit, fields[field])
    return metrics


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Render CI performance results")
    parser.add_argument("--check-id", required=True)
    parser.add_argument("--check-name", required=True)
    parser.add_argument("--log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--require-complete-iperf3-matrix",
        action="store_true",
        help=(
            "Fail unless all iperf3 directions, receiver evidence, summaries, "
            "fixed-frequency checkpoints, and the final matrix marker agree"
        ),
    )
    parser.add_argument(
        "--expect-iperf3-pairs",
        type=int,
        help="Require this many complete pairs with --require-complete-iperf3-matrix",
    )
    parser.add_argument(
        "--expect-iperf3-pair-order",
        help=(
            "Require this comma-separated pair order in the final matrix "
            "marker with --require-complete-iperf3-matrix"
        ),
    )
    parser.add_argument(
        "--expect-iperf3-duration-seconds",
        type=int,
        help="Require this requested duration in every iperf3 result and summary",
    )
    parser.add_argument(
        "--iperf3-duration-tolerance-seconds",
        type=float,
        help="Allow this many seconds between requested and elapsed duration",
    )
    parser.add_argument(
        "--expect-iperf3-streams",
        type=int,
        help="Require this stream count in every iperf3 result and summary",
    )
    parser.add_argument(
        "--expect-cpufreq-hz",
        type=int,
        help="Require complete before/after fixed-frequency evidence at this Hz",
    )
    parser.add_argument(
        "--expect-cpufreq-domains",
        help="Require complete fixed-frequency evidence for these comma-separated domains",
    )
    parser.add_argument(
        "--json-output",
        type=Path,
        help="Write github-action-benchmark metrics to this JSON file",
    )
    return parser.parse_args()


def _parse_csv_argument(value: str | None, description: str) -> tuple[str, ...]:
    if value is None:
        return ()
    parts = tuple(part.strip() for part in value.split(","))
    if not parts or any(not part for part in parts):
        raise ValueError(f"{description} must be a non-empty comma-separated list")
    return parts


def _build_iperf3_requirements(args: argparse.Namespace) -> Iperf3MatrixRequirements:
    strict_only_values = (
        args.expect_iperf3_pair_order,
        args.expect_iperf3_duration_seconds,
        args.iperf3_duration_tolerance_seconds,
        args.expect_iperf3_streams,
        args.expect_cpufreq_hz,
        args.expect_cpufreq_domains,
    )
    if not args.require_complete_iperf3_matrix:
        if args.expect_iperf3_pairs is not None:
            raise ValueError(
                "--expect-iperf3-pairs requires --require-complete-iperf3-matrix"
            )
        if any(value is not None for value in strict_only_values):
            raise ValueError(
                "iperf3 matrix expectations require --require-complete-iperf3-matrix"
            )

    expected_pairs = args.expect_iperf3_pairs
    if expected_pairs is not None and expected_pairs <= 0:
        raise ValueError("--expect-iperf3-pairs must be greater than zero")
    pair_order = _parse_csv_argument(
        args.expect_iperf3_pair_order, "--expect-iperf3-pair-order"
    )
    if len(pair_order) != len(set(pair_order)):
        raise ValueError("--expect-iperf3-pair-order contains duplicate pairs")
    if expected_pairs is not None and pair_order and len(pair_order) != expected_pairs:
        raise ValueError(
            "--expect-iperf3-pair-order length must match --expect-iperf3-pairs"
        )

    duration = (
        args.expect_iperf3_duration_seconds
        if args.expect_iperf3_duration_seconds is not None
        else IPERF3_STANDARD_DURATION_SECONDS
    )
    if duration <= 0:
        raise ValueError("--expect-iperf3-duration-seconds must be greater than zero")
    tolerance = (
        args.iperf3_duration_tolerance_seconds
        if args.iperf3_duration_tolerance_seconds is not None
        else IPERF3_DURATION_TOLERANCE_SECONDS
    )
    if not math.isfinite(tolerance) or tolerance < 0:
        raise ValueError(
            "--iperf3-duration-tolerance-seconds must be a non-negative finite value"
        )
    streams = (
        args.expect_iperf3_streams
        if args.expect_iperf3_streams is not None
        else IPERF3_STANDARD_STREAMS
    )
    if streams <= 0:
        raise ValueError("--expect-iperf3-streams must be greater than zero")
    cpufreq_hz = (
        args.expect_cpufreq_hz
        if args.expect_cpufreq_hz is not None
        else IPERF3_STANDARD_CPUFREQ_HZ
    )
    if cpufreq_hz <= 0:
        raise ValueError("--expect-cpufreq-hz must be greater than zero")

    if args.expect_cpufreq_domains is not None:
        raw_domains = _parse_csv_argument(
            args.expect_cpufreq_domains, "--expect-cpufreq-domains"
        )
        domains: list[str] = []
        for raw_domain in raw_domains:
            domain = _positive_integer(raw_domain)
            if domain is None:
                raise ValueError(
                    "--expect-cpufreq-domains must contain positive integers"
                )
            domains.append(str(domain))
        if len(domains) != len(set(domains)):
            raise ValueError("--expect-cpufreq-domains contains duplicate domains")
        cpufreq_domains = tuple(domains)
    else:
        cpufreq_domains = A76_CPUFREQ_DOMAINS

    return Iperf3MatrixRequirements(
        expected_pairs=expected_pairs,
        expected_pair_order=pair_order,
        expected_duration_seconds=duration,
        duration_tolerance_seconds=tolerance,
        expected_streams=streams,
        expected_cpufreq_hz=cpufreq_hz,
        expected_cpufreq_domains=cpufreq_domains,
    )


def main() -> int:
    args = parse_args()
    try:
        log_text = args.log.read_text(encoding="utf-8", errors="replace")
        requirements = _build_iperf3_requirements(args)
        if args.require_complete_iperf3_matrix:
            require_complete_iperf3_matrix(
                log_text,
                args.expect_iperf3_pairs,
                requirements=requirements,
            )
        report = render_report(
            args.check_id,
            args.check_name,
            log_text,
            compact_iperf3_matrix=args.require_complete_iperf3_matrix,
            iperf3_requirements=requirements,
        )
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(report, encoding="utf-8")
        if args.json_output is not None:
            benchmarks = render_benchmarks(
                log_text, iperf3_requirements=requirements
            )
            args.json_output.parent.mkdir(parents=True, exist_ok=True)
            args.json_output.write_text(
                json.dumps(benchmarks, indent=2), encoding="utf-8"
            )
    except (OSError, ValueError) as error:
        print(f"performance report failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
