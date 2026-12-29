#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Patch STruC++ output and emit the OpenPLC program metadata header."""

from __future__ import annotations

import hashlib
import re
import sys
from pathlib import Path

PROGRAM_NAME = "IndustrialTiered"
BENCH_SCAN_DECL = 'extern "C" void bench_scan(void);\n\n'
BENCH_SCAN_CALL = "    ::bench_scan();\n"

RUN_PATTERN = re.compile(
    r"(?m)^[ \t]*void\s+Program_([A-Za-z_][A-Za-z0-9_]*)::run\(\)\s*\{\r?\n"
)


def main() -> int:
    if len(sys.argv) != 4:
        print(
            "usage: patch_generated.py GENERATED_CPP DEFINES_H PROGRAM_ST",
            file=sys.stderr,
        )
        return 2

    generated_path = Path(sys.argv[1])
    defines_path = Path(sys.argv[2])
    program_path = Path(sys.argv[3])

    source = generated_path.read_text(encoding="utf-8")
    matches = list(RUN_PATTERN.finditer(source))
    if len(matches) != 1:
        print(
            f"expected exactly one PROGRAM run method, found {len(matches)}",
            file=sys.stderr,
        )
        return 1

    program_name = matches[0].group(1)
    if program_name.upper() != PROGRAM_NAME.upper():
        print(
            f"unexpected PROGRAM {program_name}; expected {PROGRAM_NAME}",
            file=sys.stderr,
        )
        return 1

    match = matches[0]
    patched = (
        BENCH_SCAN_DECL
        + source[: match.end()]
        + BENCH_SCAN_CALL
        + source[match.end() :]
    )
    generated_path.write_text(patched, encoding="utf-8")

    digest = hashlib.md5(program_path.read_bytes()).hexdigest()
    defines_path.write_text(
        "#ifndef TGOS_INDUSTRIAL_TIERED_DEFINES_H_\n"
        "#define TGOS_INDUSTRIAL_TIERED_DEFINES_H_\n"
        f'#define PROGRAM_MD5 "{digest}"\n'
        "#endif\n",
        encoding="utf-8",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
