#!/usr/bin/env python3

import argparse
import json
import math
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
RUNTIME_MEMORY_MARKER = "ARCEOS_RUNTIME_MEMORY_RESULT"
RUNTIME_MEMORY_PATTERN = re.compile(
    r"linux_pss_mib=(?P<linux>\S+) arceos_pss_mib=(?P<arceos>\S+) "
    r"reduction_percent=(?P<reduction>\S+)"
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
TIERED_BACKENDS = ("kvm", "axvisor")
TIERED_PROTOCOL = "industrial-tiered"
TIERED_BOARD = "OrangePi-5-Plus"
TIERED_METRIC = "closed_transactions_per_s"
TIERED_RESULT_FIELDS = frozenset(
    "comparable board board_id protocol period_ms periods settle_ms repeats "
    "max_batch search asset_manifest asset_manifest_files "
    "asset_manifest_sha256 kvm_closed_transactions_per_s "
    "axvisor_closed_transactions_per_s closed_change_percent "
    "improvement_percent threshold_percent verdict".split()
)
TIERED_RECORD_KEYS = {
    "RESULT": "results",
    "SUMMARY": "summaries",
    "DONE": "dones",
    "MANIFEST": "manifests",
    "FAIL": "fails",
    "SKIP": "skips",
}
TIERED_RECORD_RE = re.compile(
    r"^INDUSTRIAL_TIERED_(RESULT|SUMMARY|DONE|MANIFEST|FAIL|SKIP)"
    r"(?:\s+(.*))?$"
)
BOARD_TYPE_RE = re.compile(
    r"(?<![A-Za-z0-9_])board_type\s*[:=]\s*([A-Za-z0-9._-]+)"
)
FIELD_PATTERN = re.compile(r"(?P<key>[A-Za-z_][A-Za-z0-9_]*)=(?P<value>\[[^\]]*\]|\S+)")
ANSI_ESCAPE_PATTERN = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")

LINE_PREFIXES = ("[VM 1] ", "[VM 2] ", "[test_output] ")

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


def _industrial_tiered_float(value: str | None) -> float | None:
    try:
        number = float(value)
    except (TypeError, ValueError):
        return None
    return number if math.isfinite(number) else None


def _parse_industrial_tiered(log_text: str) -> dict[str, object]:
    parsed: dict[str, object] = {
        "results": [],
        "summaries": [],
        "dones": [],
        "manifests": [],
        "fails": [],
        "skips": [],
        "board_types": {backend: set() for backend in TIERED_BACKENDS},
        "present": False,
    }
    current: str | None = None
    for raw_line in log_text.splitlines():
        line = strip_line_prefixes(raw_line)
        if not line:
            continue
        if line.startswith("INDUSTRIAL_TIERED_"):
            parsed["present"] = True
        if match := TIERED_RECORD_RE.match(line):
            fields = parse_fields(match.group(2) or "")
            key = TIERED_RECORD_KEYS[match.group(1)]
            parsed[key].append(fields)
            backend = fields.get("backend")
            if key != "results" and backend in TIERED_BACKENDS:
                current = backend
        elif current in TIERED_BACKENDS:
            match = BOARD_TYPE_RE.search(line)
            if match:
                parsed["board_types"][current].add(match.group(1))
    return parsed


def _validate_industrial_tiered(parsed):
    invalid = (None, {"status": "uncomparable", "reason": "invalid"})
    if parsed["fails"]:
        return None, {
            "status": "failed",
            "reason": parsed["fails"][-1].get("reason", "unknown"),
        }
    if parsed["skips"]:
        skip = parsed["skips"][-1]
        return None, {
            "status": "skipped",
            "backend": skip.get("backend", ""),
            "reason": skip.get("reason", "missing-dependency"),
        }
    if len(parsed["results"]) != 1:
        return invalid
    result = parsed["results"][0]
    if result.get("comparable") == "0":
        if set(result) != {"comparable", "reason"}:
            return invalid
        return None, {
            "status": "uncomparable",
            "reason": result.get("reason") or "invalid",
        }
    if (
        result.get("comparable") != "1"
        or set(result) != TIERED_RESULT_FIELDS
        or result.get("protocol") != TIERED_PROTOCOL
        or result.get("board") != TIERED_BOARD
        or not result.get("board_id")
    ):
        return invalid

    kvm = _industrial_tiered_float(result.get("kvm_closed_transactions_per_s"))
    axvisor = _industrial_tiered_float(
        result.get("axvisor_closed_transactions_per_s")
    )
    change = _industrial_tiered_float(result.get("closed_change_percent"))
    improvement = _industrial_tiered_float(result.get("improvement_percent"))
    threshold = _industrial_tiered_float(result.get("threshold_percent"))
    if None in (kvm, axvisor, change, improvement, threshold):
        return invalid
    if kvm <= 0 or axvisor <= 0 or threshold < 0:
        return invalid
    expected_change = (axvisor - kvm) / kvm * 100.0
    verdict = "pass" if expected_change >= threshold else "below-threshold"
    if (
        abs(change - expected_change) > 0.001
        or abs(improvement - expected_change) > 0.001
        or abs(change - improvement) > 0.001
        or result.get("verdict") != verdict
    ):
        return invalid

    manifest = (
        result.get("asset_manifest"),
        result.get("asset_manifest_files"),
        (result.get("asset_manifest_sha256") or "").lower(),
    )
    if not all(manifest):
        return invalid
    manifests = parsed["manifests"]
    if (
        {row.get("backend") for row in manifests} != set(TIERED_BACKENDS)
        or any(
            (
                row.get("manifest"),
                row.get("files"),
                (row.get("sha256") or "").lower(),
            )
            != manifest
            for row in manifests
        )
    ):
        return invalid

    summaries = parsed["summaries"]
    if len(summaries) != 2 or {
        row.get("backend") for row in summaries
    } != set(TIERED_BACKENDS):
        return invalid
    for backend, expected_value in (("kvm", kvm), ("axvisor", axvisor)):
        row = next(
            row for row in summaries if row.get("backend") == backend
        )
        value = _industrial_tiered_float(row.get(TIERED_METRIC))
        if (
            row.get("valid") != "1"
            or row.get("repeats") != result.get("repeats")
            or ("board" in row and row["board"] != TIERED_BOARD)
            or value is None
            or value <= 0
            or abs(value - expected_value) > 0.001
        ):
            return invalid

    dones = parsed["dones"]
    if {row.get("backend") for row in dones} != set(TIERED_BACKENDS) or any(
        row.get("status") != "ok" for row in dones
    ):
        return invalid

    if any(
        parsed["board_types"][backend] != {TIERED_BOARD}
        for backend in TIERED_BACKENDS
    ):
        return invalid

    return {
        "kvm": kvm,
        "axvisor": axvisor,
        "improvement": improvement,
        "verdict": verdict,
    }, None


def render_industrial_tiered_report(log_text: str) -> str:
    parsed = _parse_industrial_tiered(log_text)
    if not parsed["present"]:
        return ""
    comparison, status = _validate_industrial_tiered(parsed)
    if comparison is None:
        status = status or {"status": "uncomparable", "reason": "invalid"}
        if status["status"] == "failed":
            return markdown_table(
                "Industrial tiered execution status",
                ["status", "reason"],
                [["failed", status["reason"]]],
            )
        if status["status"] == "skipped":
            return markdown_table(
                "Industrial tiered deployment status",
                ["status", "backend", "reason"],
                [
                    [
                        "skipped",
                        status.get("backend", ""),
                        status["reason"],
                    ]
                ],
            )
        return markdown_table(
            "Industrial tiered KVM vs AxVisor",
            ["status", "reason"],
            [["uncomparable", status["reason"]]],
        )
    return markdown_table(
        "Industrial tiered KVM vs AxVisor",
        ["metric", "KVM", "AxVisor", "improvement", "verdict"],
        [
            [
                "closed-loop transactions (TPS)",
                f"{comparison['kvm']:.3f}",
                f"{comparison['axvisor']:.3f}",
                f"{comparison['improvement']:.3f}%",
                comparison["verdict"],
            ]
        ],
    )


def render_industrial_tiered_benchmarks(
    log_text: str,
) -> list[dict[str, object]]:
    comparison, _status = _validate_industrial_tiered(
        _parse_industrial_tiered(log_text)
    )
    if comparison is None:
        return []
    return [
        {
            "name": "industrial-tiered/closed-transactions",
            "unit": "TPS",
            "value": comparison["axvisor"],
            "kvm_baseline": comparison["kvm"],
            "verdict": comparison["verdict"],
            "improvement_percent": comparison["improvement"],
        }
    ]


def _component_mode(check_id: str) -> str | None:
    mode = COMPONENT_CHECK_MODES.get(check_id)
    if mode is None and check_id.startswith("arceos-performance-component-"):
        raise ValueError(f"unsupported ArceOS component benchmark check: {check_id}")
    return mode


def _parse_results(log_text: str, mode: str | None):
    component_metrics = parse_component_benchmarks(log_text, mode)
    axvisor_results = parse_log(log_text)
    starry_metrics = render_starry_benchmarks(log_text)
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


def render_report(check_id: str, check_name: str, log_text: str) -> str:
    mode = _component_mode(check_id)
    component_metrics, axvisor_results, starry_metrics = _parse_results(log_text, mode)
    runtime_metrics = _runtime_memory_metrics(
        log_text, check_id, mode, axvisor_results, starry_metrics
    )
    vcpu_samples, vcpu_results, ivshmem_cases, ivshmem_results, task_switch_groups = axvisor_results
    roundtrip_cases = [case for case in ivshmem_cases if case.get("mode") == "roundtrip"]
    legacy_cases = [case for case in ivshmem_cases if "mode" not in case]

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
            render_industrial_tiered_report(log_text),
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


def parse_log(log_text: str) -> tuple[
    list[dict[str, str]], list[dict[str, str]],
    list[dict[str, str]], list[dict[str, str]],
    list[dict[str, str]],
]:
    vcpu_samples: list[dict[str, str]] = []
    vcpu_results: list[dict[str, str]] = []
    ivshmem_cases: list[dict[str, str]] = []
    ivshmem_results: list[dict[str, str]] = []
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
        if match := IVSHMEM_RESULT_PATTERN.search(line):
            fields = {"status": match.group("status")}
            fields.update(parse_fields(match.group("fields")))
            ivshmem_results.append(fields)
            roundtrip = False
    return vcpu_samples, vcpu_results, ivshmem_cases, ivshmem_results, task_switch_groups


def metric_datasize(datasize: str) -> str:
    return human_datasize(int(datasize)).replace(" ", "")


def render_benchmarks(log_text: str, check_id: str = "") -> list[dict[str, object]]:
    """Metrics in github-action-benchmark's custom JSON format."""
    mode = _component_mode(check_id)
    component_metrics, axvisor_results, starry_metrics = _parse_results(log_text, mode)
    runtime_metrics = _runtime_memory_metrics(
        log_text, check_id, mode, axvisor_results, starry_metrics
    )
    if runtime_metrics:
        return runtime_metrics
    _, vcpu_results, ivshmem_cases, _, task_switch_groups = axvisor_results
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
    for metric in component_metrics:
        benchmarks.append(
            {
                "name": f"component-bench/{metric['name']}",
                "unit": metric["unit"],
                "value": float(metric["value"]),
            }
        )
    benchmarks.extend(starry_metrics)
    benchmarks.extend(render_industrial_tiered_benchmarks(log_text))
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
    parser.add_argument("--check-id")
    parser.add_argument("--check-name")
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
        report = render_report(args.check_id, args.check_name, log_text)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(report, encoding="utf-8")
        if args.json_output is not None:
            benchmarks = render_benchmarks(log_text, args.check_id)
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
