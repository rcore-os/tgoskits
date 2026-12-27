#!/usr/bin/env python3
"""Merge per-agent harness documents into one matrix document.

Usage:
    python3 tools/merge.py --out <path> <per-agent.json...>

Each input is the document written by `harness-suite run --json-out`:

    {"agent": ..., "results": [...], "summary": {"passed": N, ...}}

The merged output is:

    {"agents": [<input objects in input order>],
     "summary": {"passed": N, "skipped": N, "failed": N}}

Exit status is 0 only when every input is valid, no agent has a failed
dimension and the required-dimension gate passes: `required` tier agents must
have PASS rows on D1_FS and D2_SHELL, and every declared capability (`caps`)
must PASS. Invalid input, duplicate agent ids, failed agents and gate
violations exit 1; gate violations still write the matrix (CI needs the rows),
while invalid input removes a stale output file so a green run can never be
inferred from a previous matrix.
"""

import argparse
import json
import os
import sys

SUMMARY_KEYS = ("passed", "skipped", "failed")
STATUS_TO_SUMMARY = {"PASS": "passed", "FAIL": "failed", "SKIP": "skipped"}
NUMERIC_FIELDS = ("elapsed_ms", "requests", "tool_calls", "tool_results", "tool_errors")


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Merge per-agent harness results into one matrix document."
    )
    parser.add_argument("--out", required=True, help="output matrix JSON path")
    parser.add_argument("inputs", nargs="+", help="per-agent JSON documents")
    return parser.parse_args(argv)


def error(message):
    print(f"merge.py: {message}", file=sys.stderr)


def is_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


def validate(data):
    """Return `(error, counts)`: an error string or None, plus per-status row
    counts. `counts` is only meaningful when `error` is None."""
    if not isinstance(data, dict):
        return "top-level value is not an object", None
    agent = data.get("agent")
    if not isinstance(agent, str) or not agent:
        return "missing or empty `agent`", None
    results = data.get("results")
    if not isinstance(results, list):
        return "missing or invalid `results` array", None
    counts = {key: 0 for key in SUMMARY_KEYS}
    for index, row in enumerate(results):
        if not isinstance(row, dict):
            return f"results[{index}] is not an object", None
        if not isinstance(row.get("id"), str) or not row.get("id"):
            return f"results[{index}] is missing `id`", None
        status = row.get("status")
        if status not in STATUS_TO_SUMMARY:
            return f"results[{index}] has invalid `status`", None
        counts[STATUS_TO_SUMMARY[status]] += 1
        for field in NUMERIC_FIELDS:
            value = row.get(field)
            if not is_int(value) or value < 0:
                return (
                    f"results[{index}].{field} is not a non-negative integer",
                    None,
                )
        if not isinstance(row.get("detail"), str):
            return f"results[{index}].detail is not a string", None
    summary = data.get("summary")
    if not isinstance(summary, dict):
        return "missing or invalid `summary` object", None
    for key in SUMMARY_KEYS:
        if not is_int(summary.get(key)):
            return f"summary.{key} is not an integer", None
        if summary[key] != counts[key]:
            return (
                f"summary.{key}={summary[key]} does not match "
                f"{counts[key]} `{key}` row(s)",
                None,
            )
    tier = data.get("tier")
    if tier not in ("required", "full", "incubating"):
        return "`tier` must be `required`, `full` or `incubating`", None
    caps = data.get("caps")
    if not isinstance(caps, list) or not all(isinstance(cap, str) and cap for cap in caps):
        return "`caps` must be an array of non-empty strings", None
    return None, counts


REQUIRED_DIMS = ("D1_FS", "D2_SHELL")


def gate_violations(data):
    """Required-dimension gate: mirrors the runner's `matrix_gate`.

    `required` tier agents must PASS D1_FS and D2_SHELL (#3412); every
    dimension the adapter declares (`caps`) must PASS — a SKIP there means the
    coverage claim is unproven. Undeclared dimensions may SKIP."""
    violations = []
    agent = data["agent"]

    def require_pass(dim, why):
        row = next((row for row in data["results"] if row["id"] == dim), None)
        if row is None:
            violations.append(f"{agent}: {dim}: {why} missing from the matrix")
        elif row["status"] != "PASS":
            violations.append(
                f"{agent}: {dim}: {why} is {row['status']} ({row['detail']}), must PASS"
            )

    if data["tier"] == "required":
        for dim in REQUIRED_DIMS:
            require_pass(dim, "required dimension")
    for cap in data["caps"]:
        require_pass(cap, "declared capability")
    return violations


def remove_stale_output(path):
    """A refused merge must not leave an earlier matrix in place."""
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    except OSError as err:
        error(f"cannot remove stale {path}: {err}")


def main(argv):
    args = parse_args(argv)

    agents = []
    seen = set()
    totals = {key: 0 for key in SUMMARY_KEYS}
    invalid = 0

    for path in args.inputs:
        try:
            with open(path, "r", encoding="utf-8") as handle:
                data = json.load(handle)
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as err:
            error(f"cannot read {path}: {err}")
            invalid += 1
            continue
        problem, counts = validate(data)
        if problem is not None:
            error(f"invalid {path}: {problem}")
            invalid += 1
            continue
        agent = data["agent"]
        if agent in seen:
            error(f"duplicate agent id `{agent}` in {path}")
            invalid += 1
            continue
        seen.add(agent)
        agents.append(data)
        for key in SUMMARY_KEYS:
            totals[key] += counts[key]
        print(
            f"{agent}: passed={counts['passed']} "
            f"skipped={counts['skipped']} failed={counts['failed']}"
        )

    if invalid:
        error(f"{invalid} invalid input(s); refusing to write {args.out}")
        remove_stale_output(args.out)
        return 1

    violations = [line for data in agents for line in gate_violations(data)]

    merged = {"agents": agents, "summary": totals}
    out_dir = os.path.dirname(os.path.abspath(args.out))
    os.makedirs(out_dir, exist_ok=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(merged, handle, indent=2, ensure_ascii=False)
        handle.write("\n")

    print(
        f"TOTAL: passed={totals['passed']} skipped={totals['skipped']} "
        f"failed={totals['failed']}"
    )
    for line in violations:
        error(line)
    return 1 if totals["failed"] or violations else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
