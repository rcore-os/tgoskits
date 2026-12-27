#!/usr/bin/env python3
"""Run the Cursor CLI suite and TUI cases on both platforms as one matrix."""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
import uuid
from pathlib import Path

DIMENSIONS = ("D1_FS", "D2_SHELL", "D3_SEARCH", "D4_GIT", "D5_NET", "D6_TUI")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--platforms", nargs="+", choices=("linux", "starry"),
        default=["linux", "starry"],
    )
    parser.add_argument(
        "--kinds", nargs="+", choices=("suite", "tui"), default=["suite", "tui"],
    )
    parser.add_argument("--output-dir", type=Path, default=None)
    parser.add_argument("--container-image", default=None)
    args = parser.parse_args()

    repo = Path(__file__).resolve().parents[4]
    root = (args.output_dir or (
        repo / "target/cursor-cli/test-results/compare")).resolve() / uuid.uuid4().hex
    root.mkdir(parents=True)
    runner = Path(__file__).with_name("run.py")

    results: dict = {}
    failures = []
    for platform in args.platforms:
        results[platform] = {}
        for kind in args.kinds:
            base = root / platform / kind
            base.mkdir(parents=True)
            command = [
                sys.executable, str(runner),
                "--platform", platform, "--case", kind,
                "--output-dir", str(base),
            ]
            if args.container_image:
                command += ["--container-image", args.container_image]
            print("+", " ".join(command), flush=True)
            proc = subprocess.run(command)
            data = None
            for entry in sorted(base.iterdir(), key=lambda item: item.stat().st_mtime, reverse=True):
                result = entry / "result.json"
                if result.is_file():
                    data = json.loads(result.read_text())
                    data["output_dir"] = str(entry)
                    break
            results[platform][kind] = data
            if proc.returncode != 0 or not data or not data.get("passed"):
                failures.append(f"{platform}/{kind}")

    matrix = {name: {} for name in DIMENSIONS}
    for platform in args.platforms:
        suite = results[platform].get("suite") or {}
        for name, item in suite.get("dimensions", {}).items():
            matrix.setdefault(name, {})[platform] = bool(item.get("passed"))
        tui = results[platform].get("tui")
        if tui is not None:
            matrix["D6_TUI"][platform] = bool(tui.get("passed"))
    for row in matrix.values():
        for platform in args.platforms:
            row.setdefault(platform, None)

    report = {
        "platforms": args.platforms,
        "kinds": args.kinds,
        "matrix": matrix,
        "results": results,
        "passed": not failures,
    }
    (root / "matrix.json").write_text(
        json.dumps(report, indent=2) + "\n", encoding="utf-8")

    def show(value):
        if value is None:
            return "-"
        return "PASS" if value else "FAIL"

    print(f"OUTPUT_DIR={root}")
    print("dimension   " + "  ".join(f"{platform:<7}" for platform in args.platforms))
    for name in DIMENSIONS:
        print(f"{name:<11} " + "  ".join(
            f"{show(matrix[name].get(platform)):<7}" for platform in args.platforms))
    if failures:
        print("CURSOR_CLI_MATRIX_FAILED " + ", ".join(failures), flush=True)
        return 1
    print("CURSOR_CLI_MATRIX_PASSED", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
