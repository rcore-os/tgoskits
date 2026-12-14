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
    r"AXVISOR_IPERF3_RESULT=(?P<status>\S+)\s*(?P<fields>.*)"
)
VIRTIO_NET_SAMPLE_FIELDS = frozenset(
    {"direction", "index", "bits", "elapsed", "throughput"}
)
VIRTIO_NET_RESULT_FIELDS = frozenset({"direction", "avg", "bits"})
RESULT_SOURCE_FIELD = "_source"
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

LINE_PREFIXES = ("[VM 1] ", "[test_output] ")

COLUMN_ORDER = (
    "status",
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


def strip_line_prefixes(line: str) -> str:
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


def virtio_net_sample_table(samples: list[dict[str, str]]) -> str:
    headers = ["direction", "index", "bits", "elapsed", "throughput"]
    rows = [
        [
            sample["direction"],
            sample["index"],
            sample["bits"],
            sample["elapsed"],
            sample["throughput"],
        ]
        for sample in samples
    ]
    return markdown_table("VirtIO-net inter-VM samples", headers, rows)


def virtio_net_result_table(results: list[dict[str, str]]) -> str:
    headers = ["status", "direction", "avg", "samples", "rounds", "bits"]
    rows = [
        [
            result["status"],
            result["direction"],
            result["avg"],
            result.get("samples", ""),
            result.get("rounds", ""),
            result["bits"],
        ]
        for result in results
    ]
    return markdown_table("VirtIO-net inter-VM result", headers, rows)


def virtio_net_iperf3_result_table(results: list[dict[str, str]]) -> str:
    headers = [
        "status",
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
            result["direction"],
            result.get("duration_seconds", ""),
            result.get("streams", ""),
            result.get("throughput_gbps", ""),
            result.get("sender", ""),
            result.get("receiver", ""),
        ]
        for result in results
    ]
    return markdown_table("Linux iperf3 inter-VM result", headers, rows)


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


def render_report(check_id: str, check_name: str, log_text: str) -> str:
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
            if iperf3_results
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
                virtio_net_samples.append(fields)
        if match := VIRTIO_NET_RESULT_PATTERN.search(line):
            fields = {"status": match.group("status")}
            fields.update(parse_fields(match.group("fields")))
            if VIRTIO_NET_RESULT_FIELDS.issubset(fields):
                fields[RESULT_SOURCE_FIELD] = "virtio-net-peer"
                virtio_net_results.append(fields)
        if match := IPERF3_RESULT_PATTERN.search(line):
            fields = parse_fields(match.group("fields"))
            fields["status"] = match.group("status")
            if "direction" in fields:
                normalize_iperf3_throughput(fields)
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


THROUGHPUT_UNIT_PATTERN = re.compile(r"(?P<value>[\d.]+)(?P<unit>Kbps|Mbps|Gbps)")


def parse_throughput_mbps(text: str) -> float:
    match = THROUGHPUT_UNIT_PATTERN.fullmatch(text)
    if match is None:
        raise ValueError(f"invalid throughput value {text!r}")
    value = float(match.group("value"))
    unit = match.group("unit")
    if unit == "Gbps":
        return value * 1000.0
    if unit == "Mbps":
        return value
    return value / 1000.0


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
            benchmarks.append(
                {
                    "name": f"virtio-net-iperf3/{result['direction']}/throughput",
                    "unit": "Gbps",
                    "value": float(result["throughput_gbps"]),
                }
            )
        elif result.get(RESULT_SOURCE_FIELD) == "virtio-net-peer" and "avg" in result:
            benchmarks.append(
                {
                    "name": f"virtio-net-peer/{result['direction']}/throughput",
                    "unit": "Mbps",
                    "value": parse_throughput_mbps(result["avg"]),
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
        "--json-output",
        type=Path,
        help="Write github-action-benchmark metrics to this JSON file",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    try:
        log_text = args.log.read_text(encoding="utf-8", errors="replace")
        report = render_report(args.check_id, args.check_name, log_text)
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
