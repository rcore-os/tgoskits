#!/usr/bin/env python3
"""Guard the guest-console detach key sequence in board benchmark configs.

Board benchmark configs drive the AxVisor shell and a guest serial console
through one captured log. Leaving a guest console is not a command: it is the
byte 0x18 followed by `h`, so the TOML has to spell it as `\\u0018h`, which
`tomllib` turns into the two characters U+0018 and `h`.

A doubled backslash (`"\\\\u0018h"`) is still valid TOML, and that is the whole
problem: the parsed value is the seven characters `\\u0018h`, the guest shell
answers `u0018h: command not found`, no detach happens and the step only fails
when its timeout expires. Nothing else in the tree reads these files: no
compiler, no formatter and no schema check can tell the two spellings apart, so
the escape has to be verified on the parsed value.

Three rules, each one about a way the escape can go wrong:

  - a detach step -- one whose `success_regex` waits for `detached VM` -- sends
    exactly `"\\x18h"` (two characters);
  - the detach sequence appears nowhere else, so a copy-pasted step cannot
    leave a non-detach step typing CAN into a shell prompt;
  - no step carries the literal text of an escape outside its own quoted shell
    text, and no step carries a control character other than a newline, a tab
    or the detach sequence itself.
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
BENCHMARK_ROOT = WORKSPACE_ROOT / "benchmarks"

DETACH_SEQUENCE = "\x18h"
DETACH_BYTE = "\x18"
DETACH_BYTE_NAME = "0x18"
# The configs spell the marker as `[Dd]etached VM`, so the leading letter lives
# in a character class and the search starts one character in.
DETACH_STEP_MARK = "etached vm"
STEP_TABLE = "shell_check_steps"

# Shell quoting: what a command quotes is script text, so a backslash there is
# the shell's business, not an escaped config value.
SHELL_QUOTED_SPAN = re.compile(r"'[^']*'|\"(?:[^\"\\]|\\.)*\"")
ESCAPE_LOOKALIKE = re.compile(
    r"\\[nrt0]|\\x[0-9a-fA-F]{2}|\\u[0-9a-fA-F]{4}|\\U[0-9a-fA-F]{8}"
)
ALLOWED_CONTROL = {"\n", "\t"}


def is_detach_step(step: dict) -> bool:
    """A step is a detach step when it waits for the console to detach."""
    patterns = step.get("success_regex") or []
    if isinstance(patterns, str):
        patterns = [patterns]
    return any(DETACH_STEP_MARK in pattern.lower() for pattern in patterns)


def display(path: Path) -> str:
    """Report workspace paths short, but keep paths outside it readable."""
    try:
        return path.relative_to(WORKSPACE_ROOT).as_posix()
    except ValueError:
        return str(path)


def validate_step(path: Path, index: int, step: dict) -> list[str]:
    command = step.get("shell_cmd")
    if command is None:
        return []

    where = f"{display(path)}: {STEP_TABLE}[{index}]"
    problems = []

    if is_detach_step(step):
        if command != DETACH_SEQUENCE:
            problems.append(
                f"{where} detach step shell_cmd={command!r} "
                f"(len={len(command)}) is not the detach sequence "
                f"{DETACH_SEQUENCE!r}; the TOML value must be the escape "
                f'"\\u0018h" with a single backslash'
            )
    elif DETACH_BYTE in command:
        problems.append(
            f"{where} shell_cmd sends {DETACH_BYTE_NAME} but the step does not "
            f"wait for a detached console"
        )

    unquoted = SHELL_QUOTED_SPAN.sub(" ", command)
    lookalike = ESCAPE_LOOKALIKE.search(unquoted)
    if lookalike:
        problems.append(
            f"{where} shell_cmd carries the literal text "
            f"{lookalike.group(0)!r} outside its shell quoting, so a "
            f"double-escaped TOML value reached the parsed command"
        )

    stray = sorted(
        {
            codepoint
            for codepoint in map(ord, command)
            if codepoint < 0x20 and chr(codepoint) not in ALLOWED_CONTROL
        }
    )
    if stray and command != DETACH_SEQUENCE:
        spelled = ", ".join(f"0x{codepoint:02x}" for codepoint in stray)
        problems.append(f"{where} shell_cmd holds control bytes {spelled}")

    return problems


def validate_config(path: Path) -> tuple[list[str], list[str]]:
    """Return (violations, detach step reports) for one board config."""
    document = tomllib.loads(path.read_text(encoding="utf-8"))
    steps = document.get(STEP_TABLE) or []
    violations: list[str] = []
    detach_lines: list[str] = []

    for index, step in enumerate(steps):
        violations.extend(validate_step(path, index, step))
        if is_detach_step(step):
            command = step.get("shell_cmd", "")
            detach_lines.append(
                f"detach step {display(path)} "
                f"{STEP_TABLE}[{index}] shell_cmd={command!r} len={len(command)}"
            )

    return violations, detach_lines


def board_configs(root: Path) -> list[Path]:
    """Every TOML under `root` that declares shell check steps."""
    found = []
    for path in sorted(root.rglob("*.toml")):
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if STEP_TABLE in text:
            found.append(path)
    return found


def main(argv: list[str]) -> int:
    targets = [Path(argument) for argument in argv] or board_configs(BENCHMARK_ROOT)
    if not targets:
        print("no board config with shell_check_steps found", file=sys.stderr)
        return 1

    violations: list[str] = []
    detach_lines: list[str] = []
    for path in targets:
        try:
            config_violations, config_detach = validate_config(path.resolve())
        except tomllib.TOMLDecodeError as error:
            violations.append(f"{path}: not valid TOML: {error}")
            continue
        violations.extend(config_violations)
        detach_lines.extend(config_detach)

    for line in detach_lines:
        print(f"ok: {line}")
    for violation in violations:
        print(f"error: {violation}", file=sys.stderr)

    if violations:
        print(
            f"{len(violations)} shell escape violation(s) in "
            f"{len(targets)} board config(s)",
            file=sys.stderr,
        )
        return 1
    print(f"ok: no shell escape violation in {len(targets)} board config(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
