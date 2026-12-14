#!/usr/bin/env python3

import argparse
import json
import re
import sys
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
IPERF3_MATRIX_PATTERN = re.compile(
    r"^AXVISOR_IPERF3_MATRIX=(?P<status>\S+)\s+pairs=(?P<pairs>\S+)\s*$"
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
VIRTIO_NET_SAMPLE_FIELDS = frozenset(
    {"direction", "index", "bits", "elapsed", "throughput"}
)
VIRTIO_NET_RESULT_FIELDS = frozenset({"direction", "avg", "bits"})
RESULT_SOURCE_FIELD = "_source"
THROUGHPUT_INPUT_UNIT_FIELD = "_throughput_input_unit"
IPERF3_MARKER_STATUS_FIELD = "_marker_status"
IPERF3_EXIT_STATUS_FIELD = "_exit_status"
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


def parse_iperf3_result(match: re.Match[str]) -> dict[str, str]:
    """Parse one result while keeping marker and process status separate."""
    fields = parse_fields(match.group("fields"))
    fields[IPERF3_MARKER_STATUS_FIELD] = match.group("status")
    fields[IPERF3_EXIT_STATUS_FIELD] = fields.get("status", "")
    # Legacy markers without an exit status retain the marker verdict. An
    # explicit non-zero or FAIL status rejects the result here and in strict
    # matrix validation below.
    fields["status"] = (
        "PASS"
        if match.group("status") == "PASS"
        and fields[IPERF3_EXIT_STATUS_FIELD] in ("", "0")
        else "FAIL"
    )
    fields.setdefault("pair", IPERF3_DEFAULT_PAIR)
    normalize_iperf3_throughput(fields)
    return fields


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
) -> tuple[str | None, list[str]]:
    """Validate the optional A76 checkpoint from already parsed serial fields."""
    if not saw_cpufreq:
        return None, []

    problems = []
    if warning_lines:
        lines = ",".join(str(line) for line in warning_lines)
        problems.append(f"A76 cpufreq runtime warning at lines {lines}")

    by_kind = {
        kind: [event for event in events if event["kind"] == kind]
        for kind in ("set", "status", "fixed", "status_readback")
    }
    for kind, expected in {
        "set": 1,
        "status": 1,
        "fixed": 2,
        "status_readback": 2,
    }.items():
        if len(by_kind[kind]) != expected:
            problems.append(f"A76 cpufreq {kind} events are incomplete or duplicated")

    for event in by_kind["set"] + by_kind["status"]:
        if (
            event.get("marker_status") != "PASS"
            or tuple(str(event.get("domains", "")).split(","))
            != A76_CPUFREQ_DOMAINS
        ):
            problems.append(
                f"A76 cpufreq {event['kind']} marker at line {event['line']} disagrees"
            )

    for kind in ("fixed", "status_readback"):
        domains = tuple(
            sorted(str(event.get("domain", "")) for event in by_kind[kind])
        )
        if domains != A76_CPUFREQ_DOMAINS:
            problems.append(f"A76 cpufreq {kind} domains disagree")

    nominal_values = {
        str(event["nominal_hz"]) for event in events if "nominal_hz" in event
    }
    if len(nominal_values) != 1:
        problems.append("A76 cpufreq nominal values disagree or are missing")
    nominal_hz = next(iter(nominal_values), None)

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

    return nominal_hz, problems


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


def virtio_net_iperf3_result_table(results: list[dict[str, str]]) -> str:
    has_new_pair = any(
        result.get("pair", IPERF3_DEFAULT_PAIR) != IPERF3_DEFAULT_PAIR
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
    title = (
        "iperf3 inter-VM result by guest pair"
        if has_new_pair
        else "Linux iperf3 inter-VM result"
    )
    return markdown_table(title, headers, rows)


def analyze_iperf3_matrix(
    log_text: str,
) -> tuple[list[dict[str, str]], list[str], str | None]:
    """Build a four-pair receiver table only from one complete final result.

    Board command echoes can contain the same marker text as real output, so
    result and gate patterns are anchored after stripping known console
    prefixes. Missing, duplicate, failed, or inconsistent directions produce
    diagnostics instead of synthetic zero/PASS rows.
    """
    results: dict[str, dict[str, list[tuple[int, dict[str, str]]]]] = {}
    gates: list[tuple[int, str, list[str]]] = []
    result_lines: list[int] = []
    cpufreq_events: list[dict[str, str | int]] = []
    cpufreq_warning_lines: list[int] = []
    saw_cpufreq = False
    for line_number, raw_line in enumerate(log_text.splitlines()):
        line = strip_line_prefixes(raw_line)
        is_shell_echo = bool(SHELL_ECHO_PATTERN.match(line))
        saw_cpufreq |= not is_shell_echo and bool(
            CPUFREQ_EVIDENCE_PATTERN.match(line)
        )
        if match := CPUFREQ_FIXED_PATTERN.match(line):
            event = parse_fields(match.group("fields"))
            event.update(kind="fixed", line=line_number)
            cpufreq_events.append(event)
        elif match := CPUFREQ_SET_PATTERN.match(line):
            event = parse_fields(match.group("fields"))
            event.update(
                kind="set",
                line=line_number,
                marker_status=match.group("status"),
            )
            cpufreq_events.append(event)
        elif match := CPUFREQ_STATUS_READBACK_PATTERN.match(line):
            event = parse_fields(match.group("fields"))
            event.update(kind="status_readback", line=line_number)
            cpufreq_events.append(event)
        elif match := CPUFREQ_STATUS_PATTERN.match(line):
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
        if match := IPERF3_RESULT_PATTERN.match(line):
            fields = parse_iperf3_result(match)
            direction = fields.get("direction")
            if direction not in ("forward", "reverse"):
                continue
            pair = fields["pair"]
            results.setdefault(pair, {}).setdefault(direction, []).append(
                (line_number, fields)
            )
            result_lines.append(line_number)
        if match := IPERF3_MATRIX_PATTERN.match(line):
            gates.append(
                (
                    line_number,
                    match.group("status"),
                    [pair for pair in match.group("pairs").split(",") if pair],
                )
            )

    nominal_hz, cpufreq_problems = validate_a76_nominal(
        cpufreq_events,
        cpufreq_warning_lines,
        result_lines,
        [gate[0] for gate in gates],
        saw_cpufreq,
    )
    problems: list[str] = list(cpufreq_problems)
    if len(gates) != 1:
        problems.append(f"expected one final matrix gate, found {len(gates)}")
        return [], problems, None
    gate_line, gate_status, expected_pairs = gates[0]
    if gate_status != "PASS":
        problems.append(f"final matrix gate status is {gate_status}")
    if not expected_pairs:
        problems.append("final matrix gate has no pairs")
    if len(expected_pairs) != len(set(expected_pairs)):
        problems.append("final matrix gate contains duplicate pairs")
    if result_lines and gate_line < max(result_lines):
        problems.append("final matrix gate precedes a direction result")
    if set(results) != set(expected_pairs):
        missing = sorted(set(expected_pairs) - set(results))
        extra = sorted(set(results) - set(expected_pairs))
        if missing:
            problems.append(f"pairs missing direction results: {','.join(missing)}")
        if extra:
            problems.append(f"direction results not listed by final gate: {','.join(extra)}")

    rows: list[dict[str, str]] = []
    for pair in expected_pairs:
        directions = results.get(pair, {})
        pair_complete = True
        selected: dict[str, dict[str, str]] = {}
        for direction in ("forward", "reverse"):
            observations = directions.get(direction, [])
            if len(observations) != 1:
                problems.append(
                    f"pair {pair} has {len(observations)} {direction} results"
                )
                pair_complete = False
                continue
            _, fields = observations[0]
            selected[direction] = fields
            marker_status = fields.get(IPERF3_MARKER_STATUS_FIELD, "")
            exit_status = fields.get(IPERF3_EXIT_STATUS_FIELD, "")
            if marker_status != "PASS":
                problems.append(
                    f"pair {pair} {direction} marker status is "
                    f"{marker_status or '<missing>'}"
                )
                pair_complete = False
            if exit_status != "0":
                problems.append(
                    f"pair {pair} {direction} exit status is "
                    f"{exit_status or '<missing>'}"
                )
                pair_complete = False
            try:
                throughput = float(fields["throughput_gbps"])
            except (KeyError, ValueError):
                throughput = 0.0
            if (
                not throughput > 0
                or throughput == float("inf")
                or throughput == float("-inf")
            ):
                problems.append(
                    f"pair {pair} {direction} has invalid receiver throughput"
                )
                pair_complete = False
        if not pair_complete:
            continue
        forward = selected["forward"]
        reverse = selected["reverse"]
        client = forward.get("sender", "")
        server = forward.get("receiver", "")
        if (
            not client
            or not server
            or reverse.get("sender") != server
            or reverse.get("receiver") != client
        ):
            problems.append(
                f"pair {pair} forward/reverse endpoints are inconsistent"
            )
            continue
        rows.append(
            {
                "pair": pair,
                "client": client,
                "server": server,
                "forward_receiver_gbps": forward["throughput_gbps"],
                "reverse_receiver_gbps": reverse["throughput_gbps"],
            }
        )

    if problems:
        return [], problems, None
    if len(rows) != len(expected_pairs):
        return [], ["incomplete matrix rows"], None
    return rows, [], nominal_hz


def iperf3_matrix_rows(
    log_text: str,
) -> tuple[list[dict[str, str]], list[str]]:
    rows, problems, _ = analyze_iperf3_matrix(log_text)
    return rows, problems


def iperf3_matrix_table(log_text: str) -> str | None:
    rows, problems, nominal_hz = analyze_iperf3_matrix(log_text)
    if problems:
        return None
    headers = ["组合", "客户端", "服务端", "正向接收端 Gbps", "反向接收端 Gbps"]
    if nominal_hz is not None:
        headers.insert(3, "A76 nominal Hz")
    table_rows = []
    for row in rows:
        table_row = [
            row["pair"],
            row["client"],
            row["server"],
            row["forward_receiver_gbps"],
            row["reverse_receiver_gbps"],
        ]
        if nominal_hz is not None:
            table_row.insert(3, nominal_hz)
        table_rows.append(table_row)
    table = markdown_table(
        "virtio-net iperf3 接收端吞吐量（Gbps）",
        headers,
        table_rows,
    )
    if nominal_hz is None:
        return table
    return (
        f"{table}\n\n"
        "A76 nominal 来自本次串口 `SET`/`STATUS` 前后复核一致的共同目标频率；"
        "`readback` 不是 PMU 实测频率。"
    )


def require_complete_iperf3_matrix(
    log_text: str, expected_pairs: int | None = None
) -> list[dict[str, str]]:
    rows, problems = iperf3_matrix_rows(log_text)
    if expected_pairs is not None and len(rows) != expected_pairs:
        problems.append(f"expected {expected_pairs} complete pairs, found {len(rows)}")
    if problems or not rows:
        detail = "; ".join(problems) or "no complete matrix rows"
        raise ValueError(f"incomplete iperf3 matrix result: {detail}")
    return rows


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
            virtio_net_iperf3_result_table(iperf3_results)
            if iperf3_results and not compact_iperf3_matrix
            else "",
            iperf3_matrix_table(log_text) or "",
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


def render_benchmarks(log_text: str) -> list[dict[str, object]]:
    """Metrics in github-action-benchmark's customBiggerIsBetter JSON format."""
    (
        _,
        vcpu_results,
        ivshmem_cases,
        _,
        task_switch_groups,
        _,
        virtio_net_results,
    ) = parse_log(log_text)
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
        help="Fail unless all final iperf3 directions and the final matrix gate agree",
    )
    parser.add_argument(
        "--expect-iperf3-pairs",
        type=int,
        help="Require this many complete pairs with --require-complete-iperf3-matrix",
    )
    parser.add_argument(
        "--json-output",
        type=Path,
        help="Write github-action-benchmark metrics to this JSON file",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    try:
        log_text = args.log.read_text(encoding="utf-8", errors="replace")
        if (
            args.expect_iperf3_pairs is not None
            and not args.require_complete_iperf3_matrix
        ):
            raise ValueError(
                "--expect-iperf3-pairs requires --require-complete-iperf3-matrix"
            )
        if args.require_complete_iperf3_matrix:
            require_complete_iperf3_matrix(log_text, args.expect_iperf3_pairs)
        report = render_report(
            args.check_id,
            args.check_name,
            log_text,
            compact_iperf3_matrix=args.require_complete_iperf3_matrix,
        )
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(report, encoding="utf-8")
        if args.json_output is not None:
            benchmarks = render_benchmarks(log_text)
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
