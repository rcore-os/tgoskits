#!/usr/bin/env python3
"""Compare native and AxVisor guest LMBench samples using ten-round medians."""

import argparse
import csv
import errno
from decimal import Decimal, InvalidOperation
from pathlib import Path
from statistics import median
import sys

ROUNDS = 10
WINDOW_US = 100_000
LIMIT = Decimal("0.05")
FREQUENCY_TOLERANCE = Decimal("0.01")
SAMPLE_FIELDS = ["round", "metric", "unit", "value", "elapsed_ms"]
IDENTITY_FIELDS = (
    "run_id", "rounds", "enough_us", "cpu_online", "root_partuuid",
    "kernel", "libc", "tools_sha256", "suite_sha256",
)
CALIBRATION_FIELDS = ("timing_overhead_us", "loop_overhead_us")
EXPECTED_SAMPLES = frozenset({
    ("syscall-null", "us"), ("syscall-read", "us"),
    ("syscall-write", "us"), ("syscall-open", "us"),
    ("syscall-stat", "us"), ("syscall-fstat", "us"),
    ("process-fork", "us"), ("context-switch-8", "us"),
    ("memory-cp", "MB/s"),
    ("memory-latency-32k", "ns"), ("memory-latency-256k", "ns"),
    ("memory-latency-2m", "ns"), ("memory-latency-16m", "ns"),
    ("pipe-latency", "us"), ("pipe-bandwidth", "MB/s"),
    ("unix-latency", "us"), ("unix-bandwidth", "MB/s"),
    ("semaphore", "us"), ("signal-install", "us"),
    ("signal-catch", "us"), ("page-fault", "us"),
    ("file-read-cached", "MB/s"), ("mmap-read-cached", "MB/s"),
})


def read_samples(path, mode):
    lines = path.read_text(encoding="utf-8").splitlines()
    if not lines or lines[-1] != "# status=complete":
        raise ValueError(f"{path}: measurement is incomplete")
    metadata = {}
    rows = []
    for line in lines:
        if line.startswith("# "):
            key, value = line[2:].split("=", 1)
            if key in metadata or not value:
                raise ValueError(f"{path}: duplicate or empty metadata field {key}")
            metadata[key] = value
        else:
            rows.append(line)
    if (metadata.get("mode") != mode or metadata["rounds"] != str(ROUNDS)
            or metadata["enough_us"] != str(WINDOW_US)):
        raise ValueError(f"{path}: invalid {mode} measurement or sampling settings")
    for field in CALIBRATION_FIELDS:
        if field not in metadata:
            raise ValueError(f"{path}: missing calibration metadata field {field}")
    try:
        timing = Decimal(metadata["timing_overhead_us"])
        loop = Decimal(metadata["loop_overhead_us"])
    except InvalidOperation as error:
        raise ValueError(f"{path}: invalid calibration metadata: {error}") from error
    if not timing.is_finite() or timing < 0 or not loop.is_finite() or loop <= 0:
        raise ValueError(f"{path}: invalid calibration metadata values")
    expected = set(range(1, ROUNDS + 1))
    reader = csv.DictReader(rows, delimiter="\t")
    if reader.fieldnames != SAMPLE_FIELDS:
        raise ValueError(f"{path}: unexpected sample columns")

    samples = {}
    for row in reader:
        if None in row or None in row.values():
            raise ValueError(f"{path}: malformed sample row")
        key = (row["metric"], row["unit"])
        round_number = int(row["round"])
        value = Decimal(row["value"])
        values = samples.setdefault(key, {})
        if (
            not key[0] or key[1] not in {"us", "ns", "MB/s"}
            or round_number not in expected or round_number in values
            or not value.is_finite() or value <= 0 or int(row["elapsed_ms"]) <= 0
        ):
            raise ValueError(f"{path}: invalid or duplicate sample for {key[0]}")
        values[round_number] = value
    if not samples or any(set(values) != expected for values in samples.values()):
        raise ValueError(f"{path}: expected {ROUNDS} samples per metric")
    missing = EXPECTED_SAMPLES - samples.keys()
    extra = samples.keys() - EXPECTED_SAMPLES
    if missing or extra:
        details = []
        if missing:
            details.append(f"missing={sorted(missing)}")
        if extra:
            details.append(f"extra={sorted(extra)}")
        raise ValueError(f"{path}: unexpected benchmark set ({'; '.join(details)})")
    return metadata, samples


def verify_conditions(native, guest):
    for field in IDENTITY_FIELDS:
        if field not in native or native[field] != guest.get(field):
            raise ValueError(f"Measurement conditions differ: {field}")
    native_mode = native.get("frequency_mode", "linux_cpufreq")
    guest_mode = guest.get("frequency_mode", "linux_cpufreq")
    if (native_mode, guest_mode) not in {
        ("linux_cpufreq", "linux_cpufreq"),
        ("linux_cpufreq", "host_fixed"),
    }:
        raise ValueError(
            f"Unsupported hardware frequency modes: native={native_mode}, guest={guest_mode}"
        )
    frequencies = [
        tuple(int(value) for value in meta[field].split(","))
        for meta in (native, guest)
        for field in ("frequency_before_khz", "frequency_after_khz")
    ]
    if any(len(reading) != 3 or min(reading) <= 0 for reading in frequencies):
        raise ValueError("Expected positive hardware frequencies for all three clusters")
    for cluster, readings in enumerate(zip(*frequencies)):
        if max(readings) > min(readings) * (1 + FREQUENCY_TOLERANCE):
            raise ValueError(f"Hardware frequency readings differ by more than 1% in cluster {cluster}")


def compare(native, guest):
    if native.keys() != guest.keys():
        raise ValueError("Native and guest benchmark items differ")
    for (metric, unit), native_values in native.items():
        baseline = median(native_values.values())
        measured = median(guest[(metric, unit)].values())
        ratio = measured / baseline
        overhead = 1 - ratio if unit == "MB/s" else ratio - 1
        yield metric, unit, baseline, measured, overhead, "PASS" if overhead <= LIMIT else "FAIL"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path)
    parser.add_argument("guest", type=Path)
    args = parser.parse_args()
    report = args.guest.with_name("comparison-median.tsv")
    try:
        native_meta, native = read_samples(args.native, "native")
        guest_meta, guest = read_samples(args.guest, "guest")
        verify_conditions(native_meta, guest_meta)
        rows = list(compare(native, guest))
    except (OSError, ValueError, KeyError, InvalidOperation) as error:
        print(f"INVALID: {error}", file=sys.stderr)
        return 2

    try:
        with report.open("w", encoding="utf-8", newline="") as stream:
            writer = csv.writer(stream, delimiter="\t", lineterminator="\n")
            writer.writerow(("metric", "unit", "native_median", "guest_median", "overhead_pct", "result"))
            for metric, unit, baseline, measured, overhead, verdict in rows:
                writer.writerow((metric, unit, f"{baseline:.6f}", f"{measured:.6f}", f"{100 * overhead:.2f}", verdict))
    except OSError as error:
        if error.errno != errno.EROFS:
            print(f"Cannot save report: {error}", file=sys.stderr)
            return 2
        report = None

    print(f"Run ID: {native_meta['run_id']}")
    print(f"Samples per metric: native={native_meta['rounds']}, guest={guest_meta['rounds']}")
    print(
        "Calibration: "
        f"native timing_overhead_us={native_meta['timing_overhead_us']} "
        f"loop_overhead_us={native_meta['loop_overhead_us']}; "
        f"guest timing_overhead_us={guest_meta['timing_overhead_us']} "
        f"loop_overhead_us={guest_meta['loop_overhead_us']}"
    )
    print(f"Overhead limit: {LIMIT:.2%}\n")
    print(f"{'Metric':<25} {'Unit':<6} {'Native median':>13} {'Guest median':>13} {'Overhead':>9}  Result")
    for metric, unit, baseline, measured, overhead, verdict in rows:
        print(f"{metric:<25} {unit:<6} {baseline:13.4f} {measured:13.4f} {overhead:+9.2%}  {verdict}")
    passed = sum(row[-1] == "PASS" for row in rows)
    result = "PASS" if passed == len(rows) else "FAIL"
    print(f"\nOverall result: {result}\nPassed: {passed}/{len(rows)}")
    print(f"Report: {report}" if report else "Report: not saved (read-only file system)")
    return 0 if result == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
