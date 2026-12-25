#!/usr/bin/env python3
"""Guard shell escape sequences in AxVisor shell-check TOML configs.

Benchmark and AxVisor test configs drive the AxVisor shell and guest serial
consoles through one captured log. Leaving a guest console is not a command:
it is the byte 0x18 followed by `h`, so the TOML has to spell it as `\\u0018h`,
which `tomllib` turns into the two characters U+0018 and `h`.

A doubled backslash (`"\\\\u0018h"`) is still valid TOML, and that is the whole
problem: the parsed value is the seven characters `\\u0018h`, the guest shell
answers `u0018h: command not found`, no detach happens and the step only fails
when its timeout expires. Nothing else in the tree reads these files: no
compiler, no formatter and no schema check can tell the two spellings apart, so
the escape has to be verified on the parsed value.

Three rules, each one about a way the escape can go wrong:

  - a detach step -- one whose `success_regex` waits for `detached VM` -- sends
    exactly `"\\x18h"` (two characters);
  - a 0x18 byte appears only as a leading `\\x18h` sequence. A bare sequence is
    accepted only when the success pattern returns to the AxVisor shell
    (`axvisor:`) or is omitted; a command that continues after it, such as
    `\\x18hvm console 1`, keeps the escape at the start and nowhere else;
  - no step carries the literal text of an escape outside its own quoted shell
    text. Benchmark configs allow only a newline, a tab or the leading detach
    sequence as control characters; AxVisor test-suit and `apps/suite` configs
    also accept the line-editing keys used by terminal tests (Ctrl-A/C/E/K/U/W
    and ESC), while the detach and literal escape checks stay unchanged.
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
BENCHMARK_ROOT = WORKSPACE_ROOT / "benchmarks"
AXVISOR_TEST_ROOT = WORKSPACE_ROOT / "test-suit" / "axvisor"
APPS_SUITE_ROOT = WORKSPACE_ROOT / "apps" / "suite"
DEFAULT_ROOTS = (
    BENCHMARK_ROOT,
    AXVISOR_TEST_ROOT,
    APPS_SUITE_ROOT,
)
TERMINAL_CONTROL_ROOTS = (AXVISOR_TEST_ROOT, APPS_SUITE_ROOT)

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
TERMINAL_ALLOWED_CONTROL = ALLOWED_CONTROL | {
    "\x01",  # Ctrl-A
    "\x03",  # Ctrl-C
    "\x05",  # Ctrl-E
    "\x0b",  # Ctrl-K
    "\x15",  # Ctrl-U
    "\x17",  # Ctrl-W
    "\x1b",  # ESC
}


def success_patterns(step: dict) -> list[str]:
    patterns = step.get("success_regex") or []
    if isinstance(patterns, str):
        return [patterns]
    return list(patterns)


def is_detach_step(step: dict) -> bool:
    """A step is a detach step when it waits for the console to detach."""
    return any(DETACH_STEP_MARK in pattern.lower() for pattern in success_patterns(step))


def returns_to_axvisor_shell(step: dict) -> bool:
    """A bare detach may finish either at the AxVisor prompt or passively."""
    patterns = success_patterns(step)
    return not patterns or any("axvisor:" in pattern.lower() for pattern in patterns)


def allowed_controls_for(path: Path) -> set[str]:
    """Keep benchmark configs strict while allowing terminal test controls."""
    for root in TERMINAL_CONTROL_ROOTS:
        try:
            path.relative_to(root)
            return TERMINAL_ALLOWED_CONTROL
        except ValueError:
            continue
    return ALLOWED_CONTROL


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
    allowed_control = allowed_controls_for(path)

    detach_step = is_detach_step(step)
    detach_prefix = command.startswith(DETACH_SEQUENCE)
    single_detach = command.count(DETACH_BYTE) == 1

    if detach_step:
        if command != DETACH_SEQUENCE:
            problems.append(
                f"{where} detach step shell_cmd={command!r} "
                f"(len={len(command)}) is not the detach sequence "
                f"{DETACH_SEQUENCE!r}; the TOML value must be the escape "
                f'"\\u0018h" with a single backslash'
            )
    elif command == DETACH_SEQUENCE:
        if not returns_to_axvisor_shell(step):
            problems.append(
                f"{where} shell_cmd sends {DETACH_BYTE_NAME} but the step does not "
                f"wait for a detached console or return to the AxVisor shell"
            )
    elif DETACH_BYTE in command and not (detach_prefix and single_detach):
        problems.append(
            f"{where} shell_cmd places {DETACH_BYTE_NAME} outside a leading "
            f"{DETACH_SEQUENCE!r} detach sequence"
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
            if codepoint < 0x20
            and chr(codepoint) not in allowed_control
            and codepoint != ord(DETACH_BYTE)
        }
    )
    if stray:
        spelled = ", ".join(f"0x{codepoint:02x}" for codepoint in stray)
        problems.append(f"{where} shell_cmd holds control bytes {spelled}")

    return problems


def validate_config(path: Path) -> tuple[list[str], list[str]]:
    """Return (violations, detach step reports) for one shell-check config."""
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


def shell_configs(root: Path) -> list[Path]:
    """Every TOML under `root` that declares shell check steps."""
    if not root.is_dir():
        return []
    found = []
    for path in sorted(root.rglob("*.toml")):
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if STEP_TABLE in text:
            found.append(path)
    return found


def discover_targets(paths: list[Path]) -> list[Path]:
    """Expand directories and preserve explicit file arguments."""
    targets = []
    for path in paths:
        resolved = path.resolve()
        if resolved.is_dir():
            targets.extend(shell_configs(resolved))
        else:
            targets.append(resolved)
    return list(dict.fromkeys(targets))


def main(argv: list[str]) -> int:
    arguments = [Path(argument) for argument in argv]
    targets = discover_targets(arguments if arguments else list(DEFAULT_ROOTS))
    if not targets:
        print("no shell-check config with shell_check_steps found", file=sys.stderr)
        return 1

    violations: list[str] = []
    detach_lines: list[str] = []
    for path in targets:
        try:
            config_violations, config_detach = validate_config(path)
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
            f"{len(targets)} shell-check config(s)",
            file=sys.stderr,
        )
        return 1
    print(f"ok: no shell escape violation in {len(targets)} shell-check config(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
