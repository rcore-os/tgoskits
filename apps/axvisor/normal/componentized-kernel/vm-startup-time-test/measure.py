#!/usr/bin/env python3
"""Measure VM startup and restart through the first interactive ArceOS prompt."""

import argparse
from collections import deque
from pathlib import Path
import re
import shlex
import statistics
import subprocess
import sys
import time
import tomllib

import pexpect


CASE = Path(__file__).resolve().parent
ROOT = CASE.parents[4]
TARGET = "aarch64-unknown-none-softfloat"
HOST = b"axvisor:/$ "
GUEST = b"arceos:/$ "
POOL_ENTRY = [b"builtin", b"1", b"arceos-startup", b"not-created"]
RUNNING_ENTRY = [b"1", b"arceos-startup", b"running"]
ATTACHED = "✓ Attached VM[1] console".encode()
DETACHED = b"[Axvisor] detached VM[1] console"
BOOT = b"ArceOS startup shell"
RESET_OK = b"VM[1] reset and started successfully"
ATTACH_COMMAND = b"vm console 1"
START_COMMAND = b"vm start --console 1"
RESET_COMMAND = b"vm reset 1"
TITLES = {"start": "Startup", "reset": "Restart"}
LIMIT_NS = 5_000_000_000


def build_guest():
    subprocess.run(
        ["cargo", "xtask", "arceos", "build", "-p", "arceos-startup-shell",
         "--target", TARGET, "--config", str(CASE / "guest-build.toml")],
        cwd=ROOT, check=True,
    )
    image = ROOT / "target/aarch64-unknown-linux-musl/release/arceos-startup-shell.bin"
    if not image.is_file() or not image.stat().st_size:
        raise RuntimeError(f"Missing guest image: {image}")


def board_command(args):
    command = ["xtask", "axvisor", "board",
               "--config", str(CASE / f"build-{TARGET}.toml"),
               "--board-config", str(CASE / "uboot-shell.toml"),
               "--board-type", args.board_type]
    if args.server:
        command.extend(["--server", args.server])
    if args.port:
        command.extend(["--port", str(args.port)])
    return command


def host_line(board, command):
    # The AxVisor editor redraws the entire line after each byte. Wait for
    # the complete echo before submitting CR, without counting typing time.
    board.send(command.encode())
    board.expect_exact(HOST + command.encode(), timeout=10)


def timing_report(action, ns):
    title = TITLES[action]
    passed = ns <= LIMIT_NS
    return f"""
========================================
       VM {title} Time Benchmark
========================================
 Guest OS       : ArceOS
 VM ID          : 1
 Initial State  : {"not-created" if action == "start" else "running"}
 Final State    : Shell Ready
 {title} Time   : {ns / 1e9:.2f} s
 Requirement    : <= {LIMIT_NS / 1e9:.2f} s
 Timing Result  : {"PASS" if passed else "FAIL"}
========================================"""


class ConsoleMonitor:
    """Time host command echoes while leaving both shells in control of input."""

    def __init__(self, board):
        self.board = board
        self.automatic_echo = None
        self.ready = False
        self.enter_times = deque(maxlen=64)
        self.partial = HOST  # run_once consumed the first prompt
        self.command = []
        self.state = None
        self.pending = None
        self.in_guest = False
        self.booted = False
        self.samples = []
        self.incomplete = False

    def keyboard(self, data):
        # Timestamp before forwarding. The final echo accounts for edits and history.
        if not self.in_guest:
            for _ in re.finditer(rb"[\r\n]", data):
                self.enter_times.append(time.monotonic_ns())
        return data

    def cancel_pending(self):
        # A later successful sample cannot validate an interrupted boot.
        if self.pending:
            self.incomplete = True
            self.pending = None

    def submitted(self, raw):
        if raw == self.automatic_echo:
            self.automatic_echo = None
            return
        self.automatic_echo = None
        self.cancel_pending()
        submitted = self.enter_times.popleft() if self.enter_times else None
        try:
            self.command = shlex.split(raw.decode(), comments=True)
        except ValueError:
            self.command = []
        match self.command:
            case ["vm", "start", "--console" | "-c", "1"] if self.state == b"not-created":
                action = "start"
            case ["vm", "reset", "1"] if self.ready and self.state == b"running":
                action = "reset"
            case _:
                return
        self.ready = False
        if submitted is not None:
            self.pending = (action, submitted)

    def line(self, raw):
        # AxVisor redraws the editable line with CR + CSI 2K on each key.
        line = re.sub(rb"\x1b\[[0-9;]*[A-Za-z]", b"", raw.rstrip(b"\r").split(b"\r")[-1])
        if self.in_guest:
            if line == DETACHED:
                self.in_guest = self.booted = False
                self.cancel_pending()
            elif line == BOOT:
                self.booted = True
            return

        prompt = re.match(rb"axvisor:[^$]*\$ ", line)
        if (self.pending and self.pending[0] == "reset" and self.automatic_echo is None
                and line == "✓ ".encode() + RESET_OK):
            self.automatic_echo = ATTACH_COMMAND
            self.board.send(ATTACH_COMMAND + b"\r")
        elif prompt:
            self.submitted(line[prompt.end():])
        elif line.startswith((ATTACHED, b"[Axvisor] attached VM[1] console")):
            self.in_guest = True
            self.enter_times.clear()
        elif self.command == ["vm", "pool"]:
            fields = line.split()
            if len(fields) >= 4 and fields[:3] == POOL_ENTRY[:3]:
                self.state = fields[3]
        elif self.command == ["vm", "list"]:
            fields = line.split()
            if len(fields) >= 3 and fields[:2] == RUNNING_ENTRY[:2]:
                self.state = fields[2]
        elif self.command[:1] == ["vm"] and line.startswith("✓ ".encode()):
            # A failed command leaves the previously confirmed state intact.
            if b"Successfully created VM[1]" in line:
                self.state = None
            elif b"VM[1] " in line:
                self.state = b"running" if self.command[1:2] in (
                    ["start"], ["reset"], ["resume"]) else None

    def serial(self, data):
        received = time.monotonic_ns()
        previous = len(self.partial)
        stream = self.partial + data
        offset = 0
        for line in stream.split(b"\n"):
            if self.in_guest and self.booted and line.startswith(GUEST):
                self.ready = True
            if self.pending and self.ready:
                action, started = self.pending
                self.pending = None
                elapsed = received - started
                self.samples.append((action, elapsed))
                report = timing_report(action, elapsed).replace("\n", "\r\n").encode()
                # Clear any prompt fragment already displayed and redraw after the report.
                clear = b"\r\x1b[2K" if offset < previous else b""
                data = (data[:max(0, offset - previous)] + clear + report
                        + b"\r\n" + stream[offset:])
            if offset + len(line) == len(stream):
                self.partial = line[-4096:]
                break
            self.line(line)
            offset += len(line) + 1
        return data


def automatic(board, case, runs):
    with (CASE / "guest/Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    expected_uname = f"ArceOS {version} aarch64".encode()
    samples = []

    def check_state(command, expected):
        host_line(board, command)
        board.send(b"\r")
        board.expect_exact(HOST, timeout=10)
        if not any(line.split()[:len(expected)] == expected for line in board.before.splitlines()):
            raise RuntimeError(f"Expected VM1 state: {expected[-1].decode()}")

    def boot(action, measure=True):
        command = START_COMMAND if action == "start" else RESET_COMMAND
        host_line(board, command.decode())
        start = time.monotonic_ns()
        board.send(b"\r")
        if action == "reset":
            board.expect_exact(HOST, timeout=20)
            if "✓ ".encode() + RESET_OK not in board.before.splitlines():
                raise RuntimeError("Missing VM1 reset confirmation")
            host_line(board, ATTACH_COMMAND.decode())
            board.send(b"\r")
        if board.expect_exact([ATTACHED, b"VM[1] failed to start", b"VM[1] reset failed",
                               b"Failed to attach VM[1] console"], timeout=20):
            raise RuntimeError(f"Could not {action} VM1 and attach its console")
        board.expect_exact(BOOT, timeout=20)
        board.expect_exact(GUEST, timeout=20)
        elapsed = time.monotonic_ns() - start
        if measure:
            samples.append((action, elapsed))
            print(timing_report(action, elapsed), flush=True)

        board.send(b"uname\r")
        board.expect_exact(GUEST, timeout=10)
        if expected_uname not in board.before.splitlines():
            raise RuntimeError("Unexpected ArceOS uname response")
        print("\nuname: PASS", flush=True)

    check_state("vm pool", POOL_ENTRY)
    boot("start", measure=case != "restart")
    if case != "startup":
        for _ in range(runs if case == "restart" else 1):
            board.send(b"\x18h")
            board.expect_exact(DETACHED, timeout=10)
            board.expect_exact(HOST, timeout=10)
            check_state("vm list", RUNNING_ENTRY)
            boot("reset")
    return samples


def run_once(args):
    board = pexpect.spawn("cargo", board_command(args), cwd=str(ROOT), echo=False)
    # pexpect's default 50 ms pre-send sleep would inflate the measurement.
    board.delaybeforesend = None
    try:
        board.logfile_read = sys.stdout.buffer
        board.expect_exact(HOST, timeout=600)
        if args.runs is None:
            # interact writes directly to stdout, including its unread buffer.
            board.logfile_read = None
            monitor = ConsoleMonitor(board)
            board.interact(escape_character=None, input_filter=monitor.keyboard,
                           output_filter=monitor.serial)
            if monitor.pending or monitor.incomplete:
                raise RuntimeError("A measured boot did not reach the new guest Shell")
            samples = monitor.samples
        else:
            samples = automatic(board, args.case or "startup", args.runs)
    finally:
        try:
            if args.runs is not None and board.isalive():
                board.send(b"\x01x")
                board.expect(pexpect.EOF, timeout=45)
        finally:
            board.close()
    if board.exitstatus != 0:
        raise RuntimeError(f"Board command failed (status {board.exitstatus})")
    return samples


def summary(action, samples):
    passed = sum(ns <= LIMIT_NS for ns in samples)
    print(f"\nVM {TITLES[action]} Time Summary")
    for i, ns in enumerate(samples, 1):
        print(f"Run {i}: {ns / 1e9:.2f} s  {'PASS' if ns <= LIMIT_NS else 'FAIL'}")
    for label, metric in [("Minimum", min), ("Maximum", max),
                          ("Average", statistics.mean), ("Median", statistics.median)]:
        print(f"{label}: {metric(samples) / 1e9:.2f} s")
    print(f"Passed: {passed}/{len(samples)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--board-type", default="BallPick-Robot-Real")
    parser.add_argument("--server")
    parser.add_argument("--port", type=int)
    parser.add_argument("--runs", type=int, help="number of automatic runs (default: manual)")
    parser.add_argument("--case", choices=("startup", "restart", "both"),
                        help="automatic test selection (default: startup)")
    args = parser.parse_args()
    if args.runs is None:
        if args.case:
            parser.error("--case requires --runs")
        if not sys.stdin.isatty():
            parser.error("Manual mode requires a terminal")
    elif args.runs < 1:
        parser.error("--runs must be positive")

    build_guest()
    if args.runs is None:
        samples = run_once(args)
        return bool(samples) and all(ns <= LIMIT_NS for _, ns in samples)

    samples = []
    sessions = 1 if args.case == "restart" else args.runs
    for number in range(1, sessions + 1):
        if number > 1:
            # The server powers down the previous session before releasing the board.
            time.sleep(12)
        print(f"\nBoard session {number}/{sessions}", flush=True)
        samples.extend(run_once(args))
    for action in TITLES:
        values = [ns for name, ns in samples if name == action]
        if values:
            summary(action, values)
    passed = all(ns <= LIMIT_NS for _, ns in samples)
    print(f"Overall Result: {'PASS' if passed else 'FAIL'}")
    return passed


if __name__ == "__main__":
    try:
        success = main()
    except (pexpect.TIMEOUT, pexpect.EOF) as error:
        print(f"\nBoard session {type(error).__name__}. Check the serial log above.",
              file=sys.stderr)
        success = False
    except (OSError, RuntimeError, EOFError, KeyboardInterrupt, subprocess.CalledProcessError,
            pexpect.ExceptionPexpect) as error:
        print(f"\n{type(error).__name__}: {error}", file=sys.stderr)
        success = False
    sys.exit(0 if success else 1)
