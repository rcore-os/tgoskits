#!/usr/bin/env python3
"""Fail unless safe-ratio's overall safe lines reach at least 85%."""

import csv
import sys

THRESHOLD = 85
COUNT_FIELDS = ("safe_lines", "unsafe_lines", "total_lines")
REQUIRED_COLUMNS = {"scope", *COUNT_FIELDS}


def parse_count(row, field):
    raw = row.get(field)
    if raw is None or not raw.isascii() or not raw.isdigit():
        raise ValueError(f"invalid {field}: {raw!r} (need non-negative integer)")
    return int(raw)


def read_overall(stream):
    reader = csv.DictReader(stream)
    if not reader.fieldnames:
        raise ValueError("empty CSV input")
    missing = REQUIRED_COLUMNS - set(reader.fieldnames)
    if missing:
        raise ValueError(f"missing required columns: {sorted(missing)}")
    overall = None
    for row in reader:
        if row.get("scope") != "overall":
            continue
        if overall is not None:
            raise ValueError("duplicate overall row")
        safe, unsafe, total = (parse_count(row, name) for name in COUNT_FIELDS)
        if safe + unsafe != total:
            raise ValueError(f"inconsistent counts: {safe}+{unsafe}!={total}")
        if total == 0:
            raise ValueError("overall zero denominator")
        overall = safe, total
    if overall is None:
        raise ValueError("missing overall row")
    return overall


def main():
    try:
        safe, total = read_overall(sys.stdin)
    except (ValueError, csv.Error) as error:
        print(f"check_safe_ratio: error: {error}", file=sys.stderr)
        return 1
    passed = safe * 100 >= total * THRESHOLD
    print(
        f"Safe Code ratio: {safe}/{total} ({safe * 100 / total:.2f}%), "
        f"threshold >={THRESHOLD}%: {'PASS' if passed else 'FAIL'}",
        file=sys.stdout if passed else sys.stderr,
    )
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
