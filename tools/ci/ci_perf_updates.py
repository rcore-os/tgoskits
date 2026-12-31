#!/usr/bin/env python3
"""Collect performance report metrics into the benchmark bridge artifact.

The benchmark matrices upload one JSON array per check.  Without expected
matrices, this helper preserves partial local collection.  When repeatable
``--expected-matrix SOURCE=JSON`` entries are provided, every source and report
must exactly match the planner before any output is written.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

PAIRED_SOURCE = "starry"


@dataclass(frozen=True)
class SourceResult:
    """The number of metrics collected for one benchmark source."""

    source: str
    count: int
    output: Path | None


def _source_name(value: str) -> str:
    """Validate a source name used as a bridge-artifact filename."""
    name = value.strip()
    allowed = set("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-")
    if not name or name in {".", ".."} or any(char not in allowed for char in name):
        raise ValueError(f"invalid source name: {value!r}")
    return name


def _report_filename(check_id: object, source: str) -> str:
    """Validate a matrix check id and return its expected report filename."""
    if (
        not isinstance(check_id, str)
        or not check_id
        or check_id in {".", ".."}
        or any(char.isspace() or char in "/\\\0" for char in check_id)
    ):
        raise ValueError(
            f"matrix for source {source!r} has an invalid performance report id: {check_id!r}"
        )
    return f"{check_id}.json"


def _load_report(path: Path, *, require_nonempty: bool) -> list[dict[str, object]]:
    """Load and validate one uploaded performance report."""
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError(f"invalid performance report {path}: {error}") from error
    if not isinstance(payload, list):
        raise ValueError(f"performance report {path} must contain a JSON array")
    if require_nonempty and not payload:
        raise ValueError(f"performance report {path} must not be empty")

    metrics: list[dict[str, object]] = []
    for metric in payload:
        if not isinstance(metric, dict):
            raise ValueError(f"performance report {path} contains a non-object metric")
        name = metric.get("name")
        unit = metric.get("unit")
        value = metric.get("value")
        if not isinstance(name, str) or not name:
            raise ValueError(f"performance report {path} has an invalid metric name")
        if not isinstance(unit, str) or not unit:
            raise ValueError(f"performance report {path} has an invalid metric unit")
        if not isinstance(value, (int, float)) or isinstance(value, bool):
            raise ValueError(f"performance report {path} has a non-numeric metric value")
        try:
            finite = math.isfinite(value)
        except OverflowError:
            finite = False
        if not finite:
            raise ValueError(
                f"performance report {path} has a non-finite metric value for {name!r}"
            )
        metrics.append(metric)
    return metrics


def _validate_paired_metrics(path: Path, metrics: list[dict[str, object]]) -> None:
    """Require matching Linux and Starry metric names and units for one check."""
    starry: dict[str, dict[str, object]] = {}
    linux: dict[str, dict[str, object]] = {}
    for metric in metrics:
        name = str(metric["name"])
        if name.startswith("linux/"):
            paired_name = name.removeprefix("linux/")
            if not paired_name:
                raise ValueError(f"{path} has an empty Linux metric name")
            linux[paired_name] = metric
        else:
            starry[name] = metric

    if set(starry) != set(linux):
        raise ValueError(f"{path} does not contain matching Starry and Linux metrics")
    mismatched = [
        name for name in sorted(starry) if starry[name]["unit"] != linux[name]["unit"]
    ]
    if mismatched:
        raise ValueError(f"{path} has mismatched units for {mismatched}")


def _parse_expected_matrices(entries: list[str]) -> dict[str, set[str]]:
    """Parse repeatable ``SOURCE=MATRIX_JSON`` plan expectations."""
    expected: dict[str, set[str]] = {}
    seen_ids: set[str] = set()
    for entry in entries:
        raw_source, separator, raw_matrix = entry.partition("=")
        if not separator or not raw_source.strip() or not raw_matrix.strip():
            raise ValueError(f"expected matrix must use 'source=json': {entry!r}")
        source = _source_name(raw_source)
        try:
            payload = json.loads(raw_matrix)
        except json.JSONDecodeError as error:
            raise ValueError(
                f"invalid matrix JSON for source {source!r}: {error}"
            ) from error
        if not isinstance(payload, dict) or not isinstance(payload.get("include"), list):
            raise ValueError(
                f"matrix for source {source!r} must contain an include array"
            )
        rows = payload["include"]
        if not rows:
            raise ValueError(f"matrix for source {source!r} must not be empty")
        for row in rows:
            if not isinstance(row, dict):
                raise ValueError(f"matrix for source {source!r} has a non-object row")
            check_id = row.get("id")
            _report_filename(check_id, source)
            if row.get("performance_report") is not True:
                raise ValueError(
                    f"matrix for source {source!r} check {check_id!r} "
                    "must set performance_report=true"
                )
            if check_id in seen_ids:
                raise ValueError(f"duplicate expected performance report {check_id!r}")
            seen_ids.add(check_id)
            expected.setdefault(source, set()).add(check_id)
    return expected


def _read_source_metrics(
    source: str,
    reports_dir: Path,
    *,
    expected_ids: set[str] | None = None,
) -> list[dict[str, object]]:
    """Read one source through the shared validation path for both modes."""
    planned = expected_ids is not None
    if not reports_dir.is_dir():
        if planned:
            raise ValueError(f"missing report directory for source {source!r}")
        return []

    paths = reports_dir.rglob("*.json") if planned else reports_dir.glob("*.json")
    actual: dict[str, Path] = {}
    for path in paths:
        if planned and path.parent != reports_dir:
            raise ValueError(f"unexpected nested report for source {source!r}: {path}")
        actual[path.name] = path

    if expected_ids is not None:
        expected_files = {
            _report_filename(check_id, source) for check_id in expected_ids
        }
        actual_files = set(actual)
        if actual_files != expected_files:
            raise ValueError(
                f"performance reports for source {source!r} do not match the plan: "
                f"missing={sorted(expected_files - actual_files)} "
                f"extra={sorted(actual_files - expected_files)}"
            )
        filenames = sorted(expected_files)
    else:
        filenames = sorted(actual)

    metrics: list[dict[str, object]] = []
    metric_names: set[str] = set()
    for filename in filenames:
        path = actual[filename]
        report_metrics = _load_report(path, require_nonempty=planned)
        for metric in report_metrics:
            name = metric["name"]
            if name in metric_names:
                raise ValueError(
                    f"source {source!r} has duplicate metric name {name!r}"
                )
            metric_names.add(name)
            metrics.append(metric)
        if planned and source == PAIRED_SOURCE:
            _validate_paired_metrics(path, report_metrics)
    return metrics


def load_report_metrics(reports_dir: Path) -> list[dict[str, object]]:
    """Load and flatten direct report arrays using the shared source reader."""
    return _read_source_metrics(str(reports_dir), reports_dir)


def collect_updates(
    sources: list[tuple[str, Path]],
    output_dir: Path,
    *,
    expected_matrices: list[str] | None = None,
) -> list[SourceResult]:
    """Collect each source into ``output_dir`` and return deterministic counts.

    Providing expected matrices switches to plan collection, which validates
    every source and report before writing any bridge artifacts.
    """
    seen: set[str] = set()
    normalized: list[tuple[str, Path]] = []
    for raw_name, reports_dir in sources:
        source = _source_name(raw_name)
        if source in seen:
            raise ValueError(f"duplicate source: {source}")
        seen.add(source)
        normalized.append((source, reports_dir))

    expected = (
        _parse_expected_matrices(expected_matrices) if expected_matrices else None
    )
    if expected is not None:
        expected_sources = set(expected)
        collected_sources = {source for source, _ in normalized}
        if expected_sources != collected_sources:
            raise ValueError(
                "expected matrix sources do not match collected sources: "
                f"missing={sorted(expected_sources - collected_sources)} "
                f"extra={sorted(collected_sources - expected_sources)}"
            )

    validated: list[tuple[str, list[dict[str, object]]]] = []
    for source, reports_dir in normalized:
        metrics = _read_source_metrics(
            source,
            reports_dir,
            expected_ids=expected.get(source) if expected is not None else None,
        )
        validated.append((source, metrics))

    output_dir.mkdir(parents=True, exist_ok=True)
    results: list[SourceResult] = []
    for source, metrics in validated:
        output_path = output_dir / f"{source}.json"
        output = output_path if metrics else None
        if output is not None:
            output.write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")
        elif output_path.exists():
            output_path.unlink()
        results.append(SourceResult(source=source, count=len(metrics), output=output))
    return results


def _write_outputs(results: list[SourceResult], output_file: Path) -> None:
    """Write machine-readable outputs for a composite/workflow step."""
    output_file.parent.mkdir(parents=True, exist_ok=True)
    counts = {result.source: result.count for result in results}
    lines = [
        f"has_updates={'true' if any(counts.values()) else 'false'}",
        f"date={datetime.now(timezone.utc).date().isoformat()}",
        f"counts={json.dumps(counts, sort_keys=True, separators=(',', ':'))}",
    ]
    with output_file.open("a", encoding="utf-8") as stream:
        stream.write("\n".join(lines) + "\n")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument(
        "--source",
        action="append",
        default=[],
        metavar="NAME=DIRECTORY",
        help="Source report directory; may be specified more than once.",
    )
    parser.add_argument(
        "--output-file",
        type=Path,
        default=None,
        help="Optional GitHub output file (defaults to GITHUB_OUTPUT).",
    )
    parser.add_argument(
        "--expected-matrix",
        action="append",
        default=[],
        metavar="SOURCE=JSON",
        help="Planner matrix JSON; one or more enable exact plan collection.",
    )
    return parser.parse_args(argv)


def parse_sources(entries: list[str]) -> list[tuple[str, Path]]:
    sources: list[tuple[str, Path]] = []
    for entry in entries:
        name, separator, directory = entry.partition("=")
        if not separator or not name.strip() or not directory.strip():
            raise ValueError(f"source must use the form 'name=directory': {entry}")
        sources.append((name, Path(directory)))
    return sources


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    output_file = args.output_file
    if output_file is None:
        output_path = os.environ.get("GITHUB_OUTPUT")
        output_file = Path(output_path) if output_path else None
    try:
        results = collect_updates(
            parse_sources(args.source),
            args.output_dir,
            expected_matrices=args.expected_matrix or None,
        )
        if output_file is not None:
            _write_outputs(results, output_file)
    except (OSError, ValueError) as error:
        print(f"::error::Collecting benchmark updates failed: {error}", file=sys.stderr)
        return 1

    for result in results:
        print(f"{result.source} metrics: {result.count}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
