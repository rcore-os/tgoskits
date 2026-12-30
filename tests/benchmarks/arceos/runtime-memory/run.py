#!/usr/bin/env python3
"""Host harness for the ArceOS versus Linux runtime memory benchmark.

Only the Python standard library is used. The harness builds the shared Rust
guest for both targets, packs a minimal Linux initramfs, runs serial QEMU
instances, samples ``/proc/<qemu-pid>/smaps_rollup`` once per second, validates
the guest protocol and workload counts, and evaluates the 15% steady-state PSS
reduction gate.
"""

from __future__ import annotations

import argparse
import csv
import dataclasses
import gzip
import hashlib
import json
import math
import os
import platform
import queue
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import TextIO

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parents[3]
GUEST_SOURCE = BENCH_DIR / "guest" / "src" / "main.rs"
ARCEOS_BUILD_CONFIG = BENCH_DIR / "arceos-build.toml"
ARCEOS_PACKAGE = "arceos-runtime-memory-bench"
ARCEOS_TARGET = "aarch64-unknown-none-softfloat"
LINUX_TARGET = "aarch64-unknown-linux-musl"
LINUX_LINKER = "aarch64-linux-musl-gcc"
QEMU_BINARY = "qemu-system-aarch64"
# Reference versions only control the difference warning; any parseable version is accepted.
QEMU_REFERENCE_VERSIONS = ("8.2.2", "11.1.1")

PROTOCOL_VERSION = 1
WORK_BYTES = 2 * 1024 * 1024
PASSES = 1
THRESHOLD_PERCENT = 15.0
FORMAL_ROUNDS = 3
ACK_DELAY_SECS = 5.0

SMAPS_KEYS = ("Pss", "Rss", "Private_Clean", "Private_Dirty", "Swap")
SAMPLE_COLUMNS = [
    "side",
    "round",
    "pid",
    "phase",
    "sample_index",
    "t_rel_s",
    "pss_kb",
    "rss_kb",
    "uss_kb",
    "swap_kb",
    "tasks_sent",
    "tasks_acked",
    "ok",
    "error",
]
TASK_COLUMNS = [
    "side",
    "round",
    "pid",
    "phase",
    "seq",
    "sent_t_rel_s",
    "received_t_rel_s",
    "ack_t_rel_s",
    "host_load_1m",
    "latency_ms",
    "sum",
    "sum2",
]
SIDE_LABELS = {"linux": "Linux", "arceos": "ArceOS"}
PHASE_LABELS = {"boot": "启动", "idle": "空闲", "warmup": "预热", "steady": "稳态"}


def display_side(side: str) -> str:
    return SIDE_LABELS.get(side, side)


def display_phase(phase: str) -> str:
    return PHASE_LABELS.get(phase, phase)


class HarnessError(RuntimeError):
    """Raised when the benchmark cannot start or cannot produce artifacts."""


class Progress:
    """Best-effort asynchronous progress writer for operator-facing output.

    Producers enqueue complete lines without blocking, so a slow terminal can
    never stall serial reading or sampling. A single daemon thread writes the
    lines, preferring the raw stderr file descriptor so interpreter shutdown
    cannot contend for Python stream buffer locks. Overflowing lines are
    dropped, and write failures such as a closed pipe stop further output.
    """

    def __init__(
        self,
        stream: TextIO | None = None,
        *,
        enabled: bool = True,
        max_pending: int = 1024,
        close_timeout: float = 2.0,
    ) -> None:
        self._enabled = enabled
        self._close_timeout = close_timeout
        self._queue: queue.Queue[str | None] = queue.Queue(maxsize=max_pending)
        self._thread: threading.Thread | None = None
        self._start_lock = threading.Lock()
        self._closed = False
        self.dropped = 0
        self._fd: int | None = None
        if stream is None:
            stream = sys.stderr
            if stream is not None:
                try:
                    self._fd = stream.fileno()
                except (AttributeError, OSError, ValueError):
                    self._fd = None
        self._stream: TextIO | None = None if self._fd is not None else stream

    def __enter__(self) -> Progress:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def host(self, text: str) -> None:
        self._enqueue(f"[宿主] {text}\n", force=False)

    def serial(self, side: str, round_index: int, line: str) -> None:
        prefix = f"[串口 {display_side(side)} 第{round_index}轮]"
        self._enqueue(f"{prefix} {line}\n", force=False)

    def error(self, text: str) -> None:
        # Errors remain visible with --quiet.
        self._enqueue(f"[宿主][错误] {text}\n", force=True)

    def warning(self, text: str) -> None:
        # Warnings remain visible with --quiet.
        self._enqueue(f"[宿主][警告] {text}\n", force=True)

    def _enqueue(self, line: str, *, force: bool) -> None:
        if self._fd is None and self._stream is None:
            return
        if not self._enabled and not force:
            return
        if not self._ensure_thread():
            return
        try:
            self._queue.put_nowait(line)
        except queue.Full:
            self.dropped += 1

    def _ensure_thread(self) -> bool:
        if self._closed:
            return False
        if self._thread is not None and self._thread.is_alive():
            return True
        with self._start_lock:
            if self._closed:
                return False
            if self._thread is None:
                self._thread = threading.Thread(
                    target=self._run, name="progress", daemon=True
                )
                self._thread.start()
            return True

    def _run(self) -> None:
        while True:
            try:
                line = self._queue.get(timeout=0.1)
            except queue.Empty:
                if self._closed:
                    return
                continue
            if line is None:
                return
            if not self._write_line(line):
                return
            if self._closed and self._queue.empty():
                return

    def _write_line(self, line: str) -> bool:
        fd = self._fd
        if fd is not None:
            try:
                os.write(fd, line.encode("utf-8", "replace"))
                return True
            except OSError:
                self._fd = None
                return False
        stream = self._stream
        if stream is None:
            return False
        try:
            stream.write(line)
            stream.flush()
            return True
        except (OSError, ValueError):
            self._stream = None
            return False

    def close(self) -> None:
        with self._start_lock:
            if self._closed:
                return
            self._closed = True
            thread = self._thread
        if thread is None:
            return
        try:
            self._queue.put_nowait(None)
        except queue.Full:
            # Drop one pending progress line so the stop marker fits.
            try:
                self._queue.get_nowait()
            except queue.Empty:
                pass
            try:
                self._queue.put_nowait(None)
            except queue.Full:
                pass
        thread.join(timeout=self._close_timeout)
        if thread.is_alive():
            # Abandon queued lines; the daemon thread stops after its current write.
            while True:
                try:
                    self._queue.get_nowait()
                except queue.Empty:
                    break


@dataclasses.dataclass(frozen=True)
class RunConfig:
    rounds: int
    warmup_secs: float
    steady_secs: float
    idle_secs: float
    sample_interval: float
    request_interval: float
    boot_timeout: float
    ack_timeout: float
    quit_timeout: float
    smoke: bool = False


@dataclasses.dataclass(frozen=True)
class SmapsSample:
    pss_kb: int
    rss_kb: int
    uss_kb: int
    swap_kb: int


@dataclasses.dataclass(frozen=True)
class PhaseStats:
    mean_kb: float
    p95_kb: float
    peak_kb: int
    total_kb: int


@dataclasses.dataclass(frozen=True)
class ProtocolEvent:
    kind: str
    fields: tuple[int, ...] = ()


@dataclasses.dataclass
class RoundResult:
    side: str
    round_index: int
    ok: bool
    error: str | None
    samples: list[dict]
    tasks: list[dict]
    smem_checks: list[dict]
    boot_seconds: float | None
    bye_count: int | None
    argv: list[str]
    serial_path: str
    cleanup_status: str
    retry_count: int = 0
    retry_reason: str | None = None


def formal_config(high_load: bool = False) -> RunConfig:
    return RunConfig(
        rounds=FORMAL_ROUNDS,
        warmup_secs=30.0,
        steady_secs=120.0,
        idle_secs=3.0,
        sample_interval=1.0,
        request_interval=0.25 if high_load else 1.0,
        boot_timeout=120.0,
        ack_timeout=15.0,
        quit_timeout=5.0,
        smoke=False,
    )


def smoke_config(high_load: bool = False) -> RunConfig:
    return RunConfig(
        rounds=1,
        warmup_secs=2.0,
        steady_secs=5.0,
        idle_secs=1.0,
        sample_interval=1.0,
        request_interval=0.25 if high_load else 1.0,
        boot_timeout=120.0,
        ack_timeout=5.0,
        quit_timeout=5.0,
        smoke=True,
    )


def expected_sample_count(duration: float, interval: float) -> int:
    """Number of events scheduled at k * interval strictly before duration."""
    if duration <= 0.0:
        return 0
    return max(1, math.ceil(duration / interval - 1e-9))


def expected_sums(seq: int, work_bytes: int, passes: int = PASSES) -> tuple[int, int]:
    cycles, remainder = divmod(work_bytes, 256)
    low = seq & 0xFF
    high = (seq >> 8) & 0xFF
    values = [((((index * 31) & 0xFF) + low) & 0xFF) ^ high for index in range(256)]
    cycle_sum = sum(value * (index + 1) for index, value in enumerate(values))
    cycle_flipped = sum(
        (value ^ 0xA5) * (index + 1) for index, value in enumerate(values)
    )
    remainder_sum = sum(
        values[index] * (index + 1) for index in range(remainder)
    )
    remainder_flipped = sum(
        (values[index] ^ 0xA5) * (index + 1) for index in range(remainder)
    )
    total = cycles * cycle_sum + remainder_sum
    total_flipped = cycles * cycle_flipped + remainder_flipped
    return total * passes, total_flipped * passes


def parse_smaps_rollup(text: str) -> tuple[SmapsSample | None, str | None]:
    fields: dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, _, rest = line.partition(":")
        parts = rest.split()
        if not parts:
            continue
        try:
            value = int(parts[0])
        except ValueError:
            continue
        fields[key.strip()] = value
    missing = [key for key in SMAPS_KEYS if key not in fields]
    if missing:
        return None, f"smaps_rollup missing fields: {', '.join(missing)}"
    uss = fields["Private_Clean"] + fields["Private_Dirty"]
    return SmapsSample(fields["Pss"], fields["Rss"], uss, fields["Swap"]), None


def sample_process(pid: int) -> tuple[SmapsSample | None, str | None]:
    path = Path(f"/proc/{pid}/smaps_rollup")
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except FileNotFoundError:
        return None, "process exited while sampling"
    except OSError as exc:
        return None, f"cannot read {path}: {exc}"
    return parse_smaps_rollup(text)


def validate_sample(sample: SmapsSample | None, read_error: str | None) -> str | None:
    if read_error:
        return read_error
    if sample is None:
        return "missing sample"
    if sample.pss_kb <= 0:
        return f"non-positive Pss ({sample.pss_kb} kB)"
    if sample.rss_kb <= 0:
        return f"non-positive Rss ({sample.rss_kb} kB)"
    if sample.uss_kb < 0:
        return f"negative USS ({sample.uss_kb} kB)"
    if sample.swap_kb != 0:
        return f"swap in use ({sample.swap_kb} kB)"
    return None


def parse_protocol_line(line: str) -> ProtocolEvent | None:
    index = line.find("RMEM ")
    if index < 0:
        return None
    tokens = line[index + len("RMEM ") :].strip().split()
    if not tokens:
        return None
    kind = tokens[0]
    try:
        values = tuple(int(token) for token in tokens[1:])
    except ValueError:
        return None
    if kind == "READY" and len(values) == 3:
        return ProtocolEvent("READY", values)
    if kind == "ACK" and len(values) == 3:
        return ProtocolEvent("ACK", values)
    if kind == "BYE" and len(values) == 1:
        return ProtocolEvent("BYE", values)
    return None


def is_fatal_serial_line(line: str) -> bool:
    return "Kernel panic" in line or "panicked at" in line


def parse_smem_output(text: str, pid: int) -> tuple[dict | None, str | None]:
    """Return only the row whose first column is exactly the target PID."""
    target = str(pid)
    for line in text.splitlines():
        parts = line.split()
        if len(parts) != 5 or parts[0] != target:
            continue
        try:
            values = [int(part) for part in parts[1:]]
        except ValueError:
            continue
        return {
            "pss_kb": values[0],
            "rss_kb": values[1],
            "uss_kb": values[2],
            "swap_kb": values[3],
        }, None
    return None, f"no valid smem row for pid {pid}"


def spotcheck_smem(
    smem_path: Path | None,
    available: bool,
    pid: int,
    *,
    side: str = "",
    round_index: int = 0,
) -> dict:
    timestamp = time.time()
    rollup, rollup_error = sample_process(pid)
    result: dict = {
        "side": side,
        "round": round_index,
        "phase": "steady",
        "pid": pid,
        "timestamp": timestamp,
        "status": "unavailable",
        "command": [],
        "reason": "",
        "rollup": None,
        "rollup_error": rollup_error or "",
        "smem": None,
        "delta_pss_kb": None,
    }
    if rollup is not None:
        result["rollup"] = {
            "pss_kb": rollup.pss_kb,
            "rss_kb": rollup.rss_kb,
            "uss_kb": rollup.uss_kb,
            "swap_kb": rollup.swap_kb,
        }
    if smem_path is None or not available:
        result["reason"] = "smem not configured or unavailable"
        return result
    command = [
        str(smem_path),
        "-H",
        "-c",
        "pid pss rss uss swap",
        "-P",
        QEMU_BINARY,
    ]
    result["command"] = command
    try:
        completed = subprocess.run(
            command, capture_output=True, text=True, timeout=5, check=False
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        result["status"] = "failed"
        result["reason"] = str(exc)
        return result
    if completed.returncode != 0:
        detail = completed.stderr.strip()[:200]
        result["status"] = "failed"
        result["reason"] = f"exit code {completed.returncode}: {detail}"
        return result
    smem_values, parse_error = parse_smem_output(completed.stdout, pid)
    if smem_values is None:
        result["status"] = "missing"
        result["reason"] = parse_error or "target pid missing from smem output"
        return result
    result["status"] = "ok"
    result["smem"] = smem_values
    if rollup is not None:
        result["delta_pss_kb"] = smem_values["pss_kb"] - rollup.pss_kb
    return result


def probe_smem(smem_path: Path | None) -> tuple[bool, str]:
    if smem_path is None:
        return False, "not configured"
    path = smem_path.expanduser()
    if not path.is_absolute():
        path = (Path.cwd() / path).resolve()
    if not path.is_file():
        return False, f"not found: {path}"
    try:
        completed = subprocess.run(
            [str(path), "--help"], capture_output=True, text=True, timeout=5, check=False
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, f"probe failed: {exc}"
    text = (completed.stdout or "") + "\n" + (completed.stderr or "")
    if completed.returncode == 0 or "Usage:" in text or "usage:" in text:
        first_line = next((line.strip() for line in text.splitlines() if line.strip()), "")
        return True, first_line or "help available"
    return False, f"probe exit code {completed.returncode}: {text.strip()[:200]}"


def host_load_1m() -> float | None:
    """Load is useful context, never proof that a measurement is invalid."""
    try:
        return round(os.getloadavg()[0], 2)
    except OSError:
        return None


def describe_ack(task: dict) -> str:
    received = task["received_t_rel_s"]
    received_text = f"{received:.3f}s" if received is not None else "n/a"
    return (
        f"seq {task['seq']} sent={task['sent_t_rel_s']:.3f}s "
        f"received={received_text} processed={task['ack_t_rel_s']:.3f}s "
        f"load1={task.get('host_load_1m')}"
    )


def run_guest_instance(
    side: str,
    round_index: int,
    argv: list[str],
    serial_path: Path,
    cfg: RunConfig,
    *,
    work_bytes: int = WORK_BYTES,
    passes: int = PASSES,
    smem_path: Path | None = None,
    smem_available: bool = False,
    sample_reader: Callable[[int], tuple[SmapsSample | None, str | None]] = sample_process,
    cwd: Path = REPO_ROOT,
    progress: Progress | None = None,
) -> RoundResult:
    serial_path.parent.mkdir(parents=True, exist_ok=True)
    serial_file = open(serial_path, "wb")
    started = time.monotonic()
    samples: list[dict] = []
    tasks: list[dict] = []
    smem_checks: list[dict] = []
    pending: dict[int, tuple[str, float]] = {}
    phase_sent: dict[str, int] = {}
    phase_acked: dict[str, int] = {}
    phase_starts: dict[str, float] = {}
    error: str | None = None
    ready_fields: tuple[int, ...] | None = None
    ready_time: float | None = None
    bye_count: int | None = None
    boot_seconds: float | None = None
    seq = 0
    lines: queue.Queue[tuple[str, float] | None] = queue.Queue()
    smem_threads: list[threading.Thread] = []

    try:
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            bufsize=0,
            cwd=str(cwd),
        )
    except OSError as exc:
        serial_file.close()
        return RoundResult(
            side=side,
            round_index=round_index,
            ok=False,
            error=f"failed to start guest process: {exc}",
            samples=[],
            tasks=[],
            smem_checks=[],
            boot_seconds=None,
            bye_count=None,
            argv=argv,
            serial_path=str(serial_path),
            cleanup_status="not-started",
        )

    assert proc.stdin is not None and proc.stdout is not None
    if progress is not None:
        progress.host(
            f"第 {round_index} 轮 · {display_side(side)} · QEMU 已启动 "
            f"PID {proc.pid}: {shlex.join(argv)}"
        )

    def reader() -> None:
        fd = proc.stdout.fileno()
        buffered = b""
        try:
            while True:
                try:
                    chunk = os.read(fd, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                received_at = time.monotonic()
                buffered += chunk
                while b"\n" in buffered:
                    raw, buffered = buffered.split(b"\n", 1)
                    line = raw.decode("utf-8", "replace").rstrip("\r")
                    lines.put((line, received_at))
                    if progress is not None:
                        progress.serial(side, round_index, line)
                try:
                    serial_file.write(chunk)
                    serial_file.flush()
                except OSError:
                    pass
            if buffered:
                tail = buffered.decode("utf-8", "replace")
                lines.put((tail, received_at))
                if progress is not None:
                    progress.serial(side, round_index, tail)
        finally:
            lines.put(None)

    thread = threading.Thread(target=reader, name=f"serial-{side}-{round_index}", daemon=True)
    thread.start()

    def fail(message: str) -> None:
        nonlocal error
        if error is None:
            error = message

    def send(text: str) -> None:
        if error is not None:
            return
        try:
            proc.stdin.write(text.encode("ascii"))
            proc.stdin.flush()
        except (BrokenPipeError, OSError) as exc:
            fail(f"failed to write command to guest: {exc}")

    def ack_timing(
        ack_seq: int, phase: str, sent: float, received: float | None, processed: float
    ) -> dict:
        reference = phase_starts[phase]
        return {
            "seq": ack_seq,
            "sent_t_rel_s": round(sent - reference, 6),
            "received_t_rel_s": round(received - reference, 6) if received is not None else None,
            "ack_t_rel_s": round(processed - reference, 6),
            "host_load_1m": host_load_1m(),
        }

    def process_line(record: tuple[str, float]) -> None:
        nonlocal ready_fields, ready_time, bye_count
        if error is not None:
            return
        line, received_at = record
        event = parse_protocol_line(line)
        if event is None:
            if "RMEM " in line:
                fail(f"malformed protocol line: {line[:160]}")
            elif is_fatal_serial_line(line):
                fail(f"guest panic line: {line[:160]}")
            return
        if event.kind == "READY":
            if ready_fields is not None:
                fail("duplicate READY line")
            elif event.fields != (PROTOCOL_VERSION, work_bytes, passes):
                fail(
                    f"READY payload {event.fields} does not match expected "
                    f"{(PROTOCOL_VERSION, work_bytes, passes)}"
                )
            else:
                ready_fields = event.fields
                ready_time = received_at
            return
        if event.kind == "ACK":
            ack_seq, seen_sum, seen_flipped = event.fields
            entry = pending.pop(ack_seq, None)
            if entry is None:
                fail(f"unexpected ACK for seq {ack_seq}")
                return
            phase_of_seq, sent_at = entry
            now = time.monotonic()
            timing = ack_timing(ack_seq, phase_of_seq, sent_at, received_at, now)
            if received_at < sent_at:
                fail(f"ACK before request: {describe_ack(timing)}")
                return
            if received_at - sent_at > cfg.ack_timeout:
                fail(f"ACK timeout after {cfg.ack_timeout:g}s: {describe_ack(timing)}")
                return
            expected = expected_sums(ack_seq, work_bytes, passes)
            if (seen_sum, seen_flipped) != expected:
                fail(
                    f"result mismatch for seq {ack_seq}: got {seen_sum},{seen_flipped}, "
                    f"expected {expected[0]},{expected[1]}"
                )
                return
            phase_acked[phase_of_seq] = phase_acked.get(phase_of_seq, 0) + 1
            if progress is not None and now - sent_at > ACK_DELAY_SECS:
                progress.warning(
                    f"第 {round_index} 轮 · {display_side(side)} · "
                    f"{display_phase(phase_of_seq)} ACK 延迟 {describe_ack(timing)}"
                )
            tasks.append(
                {
                    "side": side,
                    "round": round_index,
                    "pid": proc.pid,
                    "phase": phase_of_seq,
                    **timing,
                    "latency_ms": round((now - sent_at) * 1000.0, 3),
                    "sum": seen_sum,
                    "sum2": seen_flipped,
                }
            )
            return
        if event.kind == "BYE":
            bye_count = event.fields[0]

    def wait_for(predicate: Callable[[], bool], timeout: float) -> bool:
        deadline = time.monotonic() + timeout
        while error is None:
            check_ack_deadline()
            if error is not None or predicate():
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            try:
                line = lines.get(timeout=min(remaining, 0.05))
            except queue.Empty:
                if proc.poll() is not None:
                    fail(f"process exited unexpectedly with code {proc.returncode}")
                    return False
                continue
            if line is None:
                fail(f"serial stream closed (process exit code {proc.poll()})")
                return False
            process_line(line)
        return error is None

    def drain_available() -> None:
        # Bound this pass even if the guest keeps printing unrelated lines.
        for _ in range(lines.qsize()):
            if error is not None:
                return
            try:
                line = lines.get_nowait()
            except queue.Empty:
                return
            if line is None:
                fail(f"serial stream closed (process exit code {proc.poll()})")
                return
            process_line(line)

    def check_ack_deadline() -> None:
        if not pending or error is not None:
            return
        # Requests are inserted in send order. A timely reply can still be
        # queued while the main loop is sampling smaps_rollup.
        oldest = next(iter(pending))
        phase, sent_at = pending[oldest]
        if time.monotonic() - sent_at <= cfg.ack_timeout:
            return
        drain_available()
        if oldest in pending and error is None:
            timing = ack_timing(oldest, phase, sent_at, None, time.monotonic())
            fail(f"ACK timeout after {cfg.ack_timeout:g}s: {describe_ack(timing)}")

    def run_phase(phase_name: str, duration: float) -> None:
        nonlocal seq
        is_idle = phase_name == "idle"
        planned = 0 if is_idle else expected_sample_count(duration, cfg.request_interval)
        planned_samples = expected_sample_count(duration, cfg.sample_interval)
        phase_start = time.monotonic()
        phase_starts[phase_name] = phase_start
        phase_sent[phase_name] = 0
        phase_acked[phase_name] = 0
        if progress is not None:
            progress.host(
                f"第 {round_index} 轮 · {display_side(side)} · "
                f"{display_phase(phase_name)}阶段开始（{duration:g}s）"
            )
        next_request_at = phase_start
        next_sample_at = phase_start
        sent_count = 0
        sample_count = 0
        smem_done = False
        while error is None:
            now = time.monotonic()
            elapsed = now - phase_start
            if elapsed >= duration:
                break
            if not is_idle and sent_count < planned and now >= next_request_at:
                seq += 1
                pending[seq] = (phase_name, now)
                send(f"REQ {seq}\n")
                if error is not None:
                    break
                sent_count += 1
                phase_sent[phase_name] = sent_count
                next_request_at += cfg.request_interval
            if sample_count < planned_samples and now >= next_sample_at:
                sample, read_error = sample_reader(proc.pid)
                problem = validate_sample(sample, read_error)
                samples.append(
                    {
                        "side": side,
                        "round": round_index,
                        "pid": proc.pid,
                        "phase": phase_name,
                        "sample_index": sample_count,
                        "t_rel_s": round(now - phase_start, 3),
                        "pss_kb": sample.pss_kb if sample is not None else None,
                        "rss_kb": sample.rss_kb if sample is not None else None,
                        "uss_kb": sample.uss_kb if sample is not None else None,
                        "swap_kb": sample.swap_kb if sample is not None else None,
                        "tasks_sent": sent_count,
                        "tasks_acked": phase_acked.get(phase_name, 0),
                        "ok": problem is None,
                        "error": problem or "",
                    }
                )
                if progress is not None:
                    prefix = (
                        f"第 {round_index} 轮 · {display_side(side)} · "
                        f"{display_phase(phase_name)} {elapsed:.1f}/{duration:g}s"
                    )
                    if sample is not None:
                        progress.host(
                            f"{prefix} · PSS {sample.pss_kb} kB · "
                            f"请求 {sent_count} 已确认 {phase_acked.get(phase_name, 0)}"
                        )
                    else:
                        progress.host(f"{prefix} · 采样异常：{problem or '无样本'}")
                if problem is not None:
                    fail(f"{phase_name} sample {sample_count} invalid: {problem}")
                    break
                sample_count += 1
                next_sample_at += cfg.sample_interval
            if phase_name == "steady" and not smem_done and elapsed >= duration / 2.0:
                smem_done = True

                def run_smem_spotcheck() -> None:
                    smem_checks.append(
                        spotcheck_smem(
                            smem_path,
                            smem_available,
                            proc.pid,
                            side=side,
                            round_index=round_index,
                        )
                    )

                worker = threading.Thread(
                    target=run_smem_spotcheck,
                    name=f"smem-{side}-{round_index}",
                    daemon=True,
                )
                smem_threads.append(worker)
                worker.start()
            check_ack_deadline()
            if error is not None:
                break
            try:
                line = lines.get(timeout=0.01)
            except queue.Empty:
                if proc.poll() is not None:
                    drain_available()
                    if error is None:
                        fail(f"process exited unexpectedly with code {proc.returncode}")
                continue
            if line is None:
                fail(f"serial stream closed (process exit code {proc.poll()})")
                break
            process_line(line)
        if error is not None:
            return
        if sent_count != planned:
            fail(f"{phase_name} dispatched {sent_count} requests, expected {planned}")
            return
        if sample_count != planned_samples:
            fail(f"{phase_name} collected {sample_count} samples, expected {planned_samples}")
            return
        if not wait_for(lambda: not pending, cfg.ack_timeout):
            if error is None:
                missing = [s for s, (phase, _) in pending.items() if phase == phase_name]
                fail(f"{phase_name} missing ACKs for seq {missing}")
            return
        if phase_acked.get(phase_name, 0) != planned:
            fail(
                f"{phase_name} verified {phase_acked.get(phase_name, 0)} tasks, "
                f"expected {planned}"
            )

    cleanup_status = ""
    try:
        boot_started = started
        next_boot_sample = boot_started
        boot_sample_index = 0
        if progress is not None:
            progress.host(
                f"第 {round_index} 轮 · {display_side(side)} · "
                f"等待 READY（上限 {cfg.boot_timeout:g}s）"
            )
        while ready_fields is None and error is None:
            now = time.monotonic()
            if now - boot_started >= cfg.boot_timeout:
                fail(f"boot timeout after {cfg.boot_timeout:.1f}s waiting for READY")
                break
            if now >= next_boot_sample:
                sample, read_error = sample_reader(proc.pid)
                problem = validate_sample(sample, read_error)
                samples.append(
                    {
                        "side": side,
                        "round": round_index,
                        "pid": proc.pid,
                        "phase": "boot",
                        "sample_index": boot_sample_index,
                        "t_rel_s": round(now - boot_started, 3),
                        "pss_kb": sample.pss_kb if sample is not None else None,
                        "rss_kb": sample.rss_kb if sample is not None else None,
                        "uss_kb": sample.uss_kb if sample is not None else None,
                        "swap_kb": sample.swap_kb if sample is not None else None,
                        "tasks_sent": 0,
                        "tasks_acked": 0,
                        "ok": problem is None,
                        "error": problem or "",
                    }
                )
                if progress is not None:
                    prefix = (
                        f"第 {round_index} 轮 · {display_side(side)} · "
                        f"启动 {now - boot_started:.1f}s"
                    )
                    if sample is not None:
                        progress.host(f"{prefix} · PSS {sample.pss_kb} kB")
                    else:
                        progress.host(f"{prefix} · 采样异常：{problem or '无样本'}")
                if problem is not None:
                    fail(f"boot sample {boot_sample_index} invalid: {problem}")
                    break
                boot_sample_index += 1
                next_boot_sample += cfg.sample_interval
            remaining = cfg.boot_timeout - (time.monotonic() - boot_started)
            if remaining <= 0:
                continue
            try:
                line = lines.get(timeout=min(0.05, remaining))
            except queue.Empty:
                if proc.poll() is not None:
                    drain_available()
                    if error is None and ready_fields is None:
                        fail(f"process exited during boot with code {proc.returncode}")
                continue
            if line is None:
                if ready_fields is None:
                    fail(
                        f"serial stream closed during boot (process exit code "
                        f"{proc.poll()})"
                    )
                break
            process_line(line)
        if error is None and ready_fields is not None:
            boot_seconds = (ready_time - started) if ready_time is not None else None
            if progress is not None:
                boot_text = f"{boot_seconds:.1f}s" if boot_seconds is not None else "未知"
                progress.host(
                    f"第 {round_index} 轮 · {display_side(side)} · "
                    f"READY 已就绪，启动耗时 {boot_text}"
                )
            run_phase("idle", cfg.idle_secs)
            run_phase("warmup", cfg.warmup_secs)
            if error is None:
                run_phase("steady", cfg.steady_secs)
        if error is None:
            send("QUIT\n")
            if not wait_for(lambda: bye_count is not None, cfg.quit_timeout):
                if error is None:
                    fail("timeout waiting for BYE after QUIT")
        if error is None:
            total_sent = sum(phase_sent.values())
            if bye_count != total_sent:
                fail(f"guest completed {bye_count} tasks but host sent {total_sent}")
    finally:
        cleanup_status = "exited"
        try:
            if not proc.stdin.closed:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            proc.terminate()
            cleanup_status = "terminated"
            try:
                proc.wait(timeout=cfg.quit_timeout)
            except subprocess.TimeoutExpired:
                proc.kill()
                cleanup_status = "killed"
                try:
                    proc.wait(timeout=cfg.quit_timeout)
                except subprocess.TimeoutExpired:
                    cleanup_status = "unreaped"
        else:
            cleanup_status = f"exited({proc.returncode})"
        for worker in smem_threads:
            worker.join(timeout=6.0)
        thread.join(timeout=2.0)
        try:
            proc.stdout.close()
        except OSError:
            pass
        try:
            serial_file.close()
        except OSError:
            pass

    return RoundResult(
        side=side,
        round_index=round_index,
        ok=error is None,
        error=error,
        samples=samples,
        tasks=tasks,
        smem_checks=smem_checks,
        boot_seconds=boot_seconds,
        bye_count=bye_count,
        argv=argv,
        serial_path=str(serial_path),
        cleanup_status=cleanup_status,
    )


def ack_backlog(tasks: list[dict], sample_interval: float) -> str | None:
    """Distinguish a stalled reader/consumer from a single slow response."""
    for index, task in enumerate(tasks):
        received = task["received_t_rel_s"]
        sent = task["sent_t_rel_s"]
        if task["ack_t_rel_s"] - received > ACK_DELAY_SECS:
            return f"host queue: {describe_ack(task)}"
        if received - sent <= ACK_DELAY_SECS:
            continue
        # Look for replies read within one sample interval to requests
        # actually dispatched over at least three intervals.
        for later in tasks[index + 1:]:
            if later["received_t_rel_s"] - received > sample_interval:
                break
            if later["sent_t_rel_s"] - sent >= 3 * sample_interval:
                return f"serial burst: {describe_ack(task)}, {describe_ack(later)}"
    return None


def validate_round_result(
    result: RoundResult,
    cfg: RunConfig,
    *,
    work_bytes: int = WORK_BYTES,
    passes: int = PASSES,
) -> list[str]:
    errors: list[str] = []
    if result.error:
        errors.append(result.error)
    if result.cleanup_status == "unreaped":
        errors.append("guest process was not reaped")
    expected_requests = {
        "idle": 0,
        "warmup": expected_sample_count(cfg.warmup_secs, cfg.request_interval),
        "steady": expected_sample_count(cfg.steady_secs, cfg.request_interval),
    }
    expected_samples = {
        "idle": expected_sample_count(cfg.idle_secs, cfg.sample_interval),
        "warmup": expected_sample_count(cfg.warmup_secs, cfg.sample_interval),
        "steady": expected_sample_count(cfg.steady_secs, cfg.sample_interval),
    }
    total_expected_tasks = sum(expected_requests.values())
    task_seqs = [task.get("seq") for task in result.tasks]
    if len(task_seqs) != total_expected_tasks:
        errors.append(
            f"verified task count {len(task_seqs)} != expected {total_expected_tasks}"
        )
    elif sorted(task_seqs) != list(range(1, total_expected_tasks + 1)):
        errors.append("task sequence numbers are not a contiguous 1..N range")
    if result.bye_count is None and not result.error:
        errors.append("missing guest BYE")
    elif result.bye_count is not None and result.bye_count != len(task_seqs):
        errors.append(
            f"guest BYE count {result.bye_count} != verified tasks {len(task_seqs)}"
        )
    for phase in ("idle", "warmup", "steady"):
        phase_tasks = [task for task in result.tasks if task.get("phase") == phase]
        if len(phase_tasks) != expected_requests[phase]:
            errors.append(
                f"{phase} verified tasks {len(phase_tasks)} != expected "
                f"{expected_requests[phase]}"
            )
        for task in phase_tasks:
            seq = task.get("seq")
            if not isinstance(seq, int):
                errors.append(f"{phase} task has non-integer seq")
                continue
            expected = expected_sums(seq, work_bytes, passes)
            if (task.get("sum"), task.get("sum2")) != expected:
                errors.append(f"{phase} task seq {seq} checksum does not match expected")
        backlog = ack_backlog(phase_tasks, cfg.sample_interval)
        if backlog:
            errors.append(f"{phase} ACK backlog {backlog}")
        phase_samples = [sample for sample in result.samples if sample.get("phase") == phase]
        if len(phase_samples) != expected_samples[phase]:
            errors.append(
                f"{phase} sample count {len(phase_samples)} != expected "
                f"{expected_samples[phase]}"
            )
        previous_t: float | None = None
        for sample in phase_samples:
            index = sample.get("sample_index")
            if not sample.get("ok", True):
                errors.append(
                    f"{phase} sample {index} invalid: {sample.get('error') or 'bad sample'}"
                )
            pss = sample.get("pss_kb")
            rss = sample.get("rss_kb")
            uss = sample.get("uss_kb")
            swap = sample.get("swap_kb")
            if not all(isinstance(value, int) for value in (pss, rss, uss, swap)):
                errors.append(f"{phase} sample {index} has missing metrics")
            else:
                if pss <= 0:
                    errors.append(f"{phase} sample {index} non-positive Pss {pss}")
                if rss <= 0:
                    errors.append(f"{phase} sample {index} non-positive Rss {rss}")
                if uss < 0:
                    errors.append(f"{phase} sample {index} negative USS {uss}")
                if swap != 0:
                    errors.append(f"{phase} sample {index} swap in use {swap} kB")
            t_rel = sample.get("t_rel_s")
            if not isinstance(t_rel, (int, float)):
                errors.append(f"{phase} sample {index} has no timestamp")
                continue
            if previous_t is not None:
                gap = t_rel - previous_t
                if gap <= 0:
                    errors.append(f"{phase} sample timestamps are not increasing")
                elif gap > 3.0 * cfg.sample_interval + 1e-9:
                    errors.append(
                        f"{phase} sampling gap {gap:.2f}s exceeds "
                        f"{3.0 * cfg.sample_interval:.2f}s"
                    )
            previous_t = t_rel
    return errors


def is_pure_timing_error(errors: list[str]) -> bool:
    """Only a complete, otherwise verified round is eligible for a retry."""
    return bool(errors) and all(
        re.match(r"^(idle|warmup|steady) (sampling gap|ACK backlog) ", error) is not None
        for error in errors
    )


def run_round_with_sampling_retry(
    side: str,
    round_index: int,
    output: Path,
    cfg: RunConfig,
    run_attempt: Callable[[Path], RoundResult],
    *,
    work_bytes: int = WORK_BYTES,
    passes: int = PASSES,
    progress: Progress | None = None,
) -> tuple[RoundResult, list[dict]]:
    """Share one retry budget between sampling gaps and verified ACK stalls."""

    def run_validated(serial_path: Path) -> tuple[RoundResult, list[str]]:
        result = run_attempt(serial_path)
        errors = validate_round_result(
            result,
            cfg,
            work_bytes=work_bytes,
            passes=passes,
        )
        if errors:
            result.ok = False
            result.error = "; ".join(dict.fromkeys(errors))
        return result, errors

    serial_path = output / "serial" / f"{side}-round{round_index}.log"
    first, errors = run_validated(serial_path)
    if first.ok or not is_pure_timing_error(errors):
        return first, []

    retry_path = output / "serial" / f"{side}-round{round_index}-retry1.log"
    first_failure = {
        "side": first.side,
        "round": first.round_index,
        "attempt": 1,
        "error": first.error,
        "serial_path": first.serial_path,
        "sample_count": len(first.samples),
        "task_count": len(first.tasks),
    }
    if progress is not None:
        progress.warning(
            f"第 {round_index}/{cfg.rounds} 轮 · {display_side(side)} · "
            f"采样间隔超限或 ACK 积压，保留首次失败记录（{serial_path.name}）并重试一次："
            f"{first.error}"
        )
    retry, _errors = run_validated(retry_path)
    retry.retry_count = 1
    retry.retry_reason = first.error
    return retry, [first_failure]


def percentile_nearest_rank(sorted_values: list[int], percentile: float) -> int:
    if not sorted_values:
        raise ValueError("no samples for percentile")
    rank = math.ceil(percentile / 100.0 * len(sorted_values))
    index = min(max(rank - 1, 0), len(sorted_values) - 1)
    return sorted_values[index]


def compute_phase_stats(samples: list[dict]) -> PhaseStats:
    pss_values: list[int] = []
    for sample in samples:
        pss = sample.get("pss_kb")
        if not isinstance(pss, int) or pss <= 0:
            raise ValueError("steady sample has invalid Pss")
        pss_values.append(pss)
    if not pss_values:
        raise ValueError("no steady samples")
    total_kb = sum(pss_values)
    ordered = sorted(pss_values)
    return PhaseStats(
        mean_kb=total_kb / len(pss_values),
        p95_kb=float(percentile_nearest_rank(ordered, 95.0)),
        peak_kb=ordered[-1],
        total_kb=total_kb,
    )


def evaluate_gate(
    linux_round_sums_kb: list[int],
    arceos_round_sums_kb: list[int],
    *,
    required_rounds: int = FORMAL_ROUNDS,
    smoke: bool = False,
) -> dict:
    linux_median = (
        statistics.median(linux_round_sums_kb) if linux_round_sums_kb else None
    )
    arceos_median = (
        statistics.median(arceos_round_sums_kb) if arceos_round_sums_kb else None
    )
    improvement: float | None = None
    if linux_median is not None and arceos_median is not None and linux_median > 0:
        improvement = 100.0 * (linux_median - arceos_median) / linux_median
    result: dict = {
        "smoke": smoke,
        "required_rounds": required_rounds,
        "linux_round_sum_kb": list(linux_round_sums_kb),
        "arceos_round_sum_kb": list(arceos_round_sums_kb),
        "linux_median_sum_kb": linux_median,
        "arceos_median_sum_kb": arceos_median,
        "improvement_percent": improvement,
        "threshold_percent": THRESHOLD_PERCENT,
        "formal": False,
        "passed": None,
        "verdict": "",
        "reasons": [],
    }
    reasons: list[str] = result["reasons"]
    if smoke:
        result["verdict"] = "smoke-self-check"
        reasons.append(
            "short smoke run only validates the harness and never yields a formal verdict"
        )
        return result
    if len(linux_round_sums_kb) != required_rounds:
        reasons.append(
            f"Linux has {len(linux_round_sums_kb)} valid rounds, required {required_rounds}"
        )
    if len(arceos_round_sums_kb) != required_rounds:
        reasons.append(
            f"ArceOS has {len(arceos_round_sums_kb)} valid rounds, required {required_rounds}"
        )
    if reasons:
        result["passed"] = False
        result["verdict"] = "insufficient-rounds"
        return result
    if improvement is None:
        reasons.append("Linux median round PSS sum must be positive")
        result["passed"] = False
        result["verdict"] = "invalid-baseline"
        return result
    linux_exact = int(linux_median)
    arceos_exact = int(arceos_median)
    exact_pass = 20 * arceos_exact <= 17 * linux_exact
    result["formal"] = True
    result["exact_check"] = {
        "linux_median_sum_kb": linux_exact,
        "arceos_median_sum_kb": arceos_exact,
        "lhs_20_arceos": 20 * arceos_exact,
        "rhs_17_linux": 17 * linux_exact,
    }
    result["passed"] = exact_pass
    result["verdict"] = "pass" if result["passed"] else "fail-threshold"
    reasons.append(
        f"exact check 20*ArceOS={20 * arceos_exact} <= 17*Linux={17 * linux_exact} "
        f"is {str(exact_pass).lower()}; display improvement {improvement:.6f}% "
        f"against {THRESHOLD_PERCENT}%"
    )
    return result


def _cpio_entry(
    ino: int,
    name: bytes,
    mode: int,
    data: bytes,
    *,
    nlink: int = 1,
    rdevmajor: int = 0,
    rdevminor: int = 0,
) -> bytes:
    name_bytes = name + b"\0"
    fields = (
        ino,
        mode,
        0,
        0,
        nlink,
        0,
        len(data),
        0,
        0,
        rdevmajor,
        rdevminor,
        len(name_bytes),
        0,
    )
    header = b"070701" + b"".join(f"{value:08x}".encode("ascii") for value in fields)
    entry = header + name_bytes
    entry += b"\0" * ((4 - len(entry) % 4) % 4)
    entry += data
    entry += b"\0" * ((4 - len(entry) % 4) % 4)
    return entry


def build_initramfs(init_path: Path, output_path: Path) -> None:
    init_data = init_path.read_bytes()
    entries = [
        _cpio_entry(1, b"dev", 0o040755, b"", nlink=2),
        _cpio_entry(2, b"dev/console", 0o020600, b"", rdevmajor=5, rdevminor=1),
        _cpio_entry(3, b"dev/null", 0o020666, b"", rdevmajor=1, rdevminor=3),
        _cpio_entry(4, b"init", 0o100755, init_data),
    ]
    trailer = _cpio_entry(0, b"TRAILER!!!", 0, b"", nlink=1)
    archive = b"".join(entries) + trailer
    output_path.write_bytes(gzip.compress(archive, mtime=0))


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def run_logged(
    command: list[str], log_path: Path, cwd: Path = REPO_ROOT
) -> subprocess.CompletedProcess:
    completed = subprocess.run(
        command,
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=False,
    )
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with open(log_path, "w", encoding="utf-8") as log:
        log.write("$ " + " ".join(shlex.quote(part) for part in command) + "\n")
        if completed.stdout:
            log.write(completed.stdout)
        if completed.stderr:
            log.write(completed.stderr)
        log.write(f"\n[exit code {completed.returncode}]\n")
    return completed


def find_llvm_objcopy() -> str | None:
    try:
        sysroot = subprocess.run(
            ["rustc", "--print", "sysroot"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
        version = subprocess.run(
            ["rustc", "-vV"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError):
        return shutil.which("rust-objcopy")
    match = re.search(r"^host:\s*(\S+)$", version, flags=re.MULTILINE)
    if match:
        candidate = (
            Path(sysroot)
            / "lib"
            / "rustlib"
            / match.group(1)
            / "bin"
            / "llvm-objcopy"
        )
        if candidate.is_file():
            return str(candidate)
    return shutil.which("rust-objcopy") or shutil.which("llvm-objcopy")


def build_arceos_guest(
    output_dir: Path, progress: Progress | None = None
) -> tuple[Path, list[str]]:
    build_log = output_dir / "build-arceos.log"
    command = [
        "cargo",
        "xtask",
        "arceos",
        "build",
        "--preset",
        "qemu-aarch64",
        "-p",
        ARCEOS_PACKAGE,
        "--config",
        str(ARCEOS_BUILD_CONFIG),
    ]
    if progress is not None:
        progress.host(f"构建 ArceOS guest：{shlex.join(command)}（日志 {build_log}）")
    completed = run_logged(command, build_log)
    if completed.returncode != 0:
        tail = "\n".join((completed.stdout + completed.stderr).splitlines()[-20:])
        raise HarnessError(f"ArceOS guest build failed:\n{tail}")
    if progress is not None:
        progress.host("ArceOS guest 构建完成（退出码 0）")
    commands = [command]
    combined = "\n".join(part for part in (completed.stdout, completed.stderr) if part)

    def reported_paths(pattern: str) -> list[Path]:
        paths: list[Path] = []
        for match in re.findall(pattern, combined, flags=re.MULTILINE):
            path = Path(match.strip())
            if not path.is_absolute():
                path = REPO_ROOT / path
            paths.append(path)
        return paths

    reported_bins = reported_paths(r"^\s*bin:\s*(\S+)\s*$")
    reported_bins += reported_paths(r"^\[axbuild\] cargo build bin=(\S+)\s*$")
    reported_elfs = reported_paths(r"^\s*elf:\s*(\S+)\s*$")
    reported_elfs += reported_paths(r"^\[axbuild\] cargo build elf=(\S+)\s*$")
    for candidate in reversed(reported_bins):
        if candidate.is_file() and candidate.stat().st_size > 0:
            return candidate, commands
    for elf in reversed(reported_elfs):
        if not elf.is_file() or elf.stat().st_size == 0:
            continue
        objcopy = find_llvm_objcopy()
        if not objcopy:
            raise HarnessError(
                f"ArceOS ELF exists at {elf} but no objcopy tool was found to create a .bin"
            )
        bin_path = elf.with_suffix(".bin")
        convert = [objcopy, "-O", "binary", str(elf), str(bin_path)]
        if progress is not None:
            progress.host(f"转换 ArceOS ELF 为 raw bin：{elf} -> {bin_path}")
        completed_convert = run_logged(
            convert, output_dir / "logs" / "convert-arceos-bin.log"
        )
        commands.append(convert)
        if completed_convert.returncode != 0 or not bin_path.is_file():
            raise HarnessError(
                f"failed to convert ArceOS ELF {elf} to raw binary:\n"
                f"{completed_convert.stderr[-1000:]}"
            )
        return bin_path, commands
    raise HarnessError(
        "ArceOS build did not explicitly report a usable bin or elf artifact in "
        "stdout/stderr; refusing to use unverified artifact paths"
    )


def build_linux_init(
    output_dir: Path, progress: Progress | None = None
) -> tuple[Path, list[str]]:
    init_path = output_dir / "linux-init"
    build_log = output_dir / "build-linux-init.log"
    command = [
        "rustc",
        "--edition",
        "2024",
        "--target",
        LINUX_TARGET,
        "-O",
        "-C",
        f"linker={LINUX_LINKER}",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "strip=symbols",
        "--check-cfg",
        'cfg(feature, values("arceos"))',
        "-o",
        str(init_path),
        str(GUEST_SOURCE),
    ]
    if progress is not None:
        progress.host(f"构建 Linux init：{shlex.join(command)}（日志 {build_log}）")
    completed = run_logged(command, build_log)
    if completed.returncode != 0 or not init_path.is_file():
        tail = "\n".join((completed.stdout + completed.stderr).splitlines()[-20:])
        raise HarnessError(f"Linux guest build failed:\n{tail}")
    if progress is not None:
        progress.host(f"Linux init 构建完成：{init_path}")
    return init_path, [command]


def parse_qemu_version(version_line: str) -> tuple[int, int, int] | None:
    match = re.match(
        r"QEMU emulator version (\d+)\.(\d+)\.(\d+)(?:\s|$)",
        version_line,
    )
    if match is None:
        return None
    return (int(match[1]), int(match[2]), int(match[3]))


def qemu_version_warning(version_line: str) -> str | None:
    parsed = parse_qemu_version(version_line)
    if parsed is None:
        return None
    version = ".".join(str(part) for part in parsed)
    if version in QEMU_REFERENCE_VERSIONS:
        return None
    references = "、".join(QEMU_REFERENCE_VERSIONS)
    return f"QEMU {version} 与参考版本（{references}）不同；将继续运行"


def resolve_qemu() -> tuple[str, str]:
    path = shutil.which(QEMU_BINARY)
    if not path:
        raise HarnessError(f"{QEMU_BINARY} was not found on PATH")
    try:
        completed = subprocess.run(
            [path, "--version"], capture_output=True, text=True, timeout=10, check=False
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise HarnessError(f"cannot run {path} --version: {exc}") from exc
    text = (completed.stdout or completed.stderr).strip()
    version_line = text.splitlines()[0] if text else ""
    parsed = parse_qemu_version(version_line)
    if completed.returncode or parsed is None:
        raise HarnessError(
            f"parseable {QEMU_BINARY} version from PATH required, got {path}: "
            f"{version_line or 'unknown version'}"
        )
    return path, version_line


def qemu_base_args(qemu_path: str) -> list[str]:
    # mem-merge is disabled to keep PSS accounting free of KSM merging, TCG is
    # explicit, and no memory preallocation or network device is attached.
    return [
        qemu_path,
        "-machine",
        "virt,mem-merge=off",
        "-cpu",
        "cortex-a72",
        "-m",
        "512M",
        "-smp",
        "1",
        "-display",
        "none",
        "-monitor",
        "none",
        "-serial",
        "stdio",
        "-nic",
        "none",
        "-no-reboot",
        "-accel",
        "tcg",
    ]


def build_guest_argvs(
    qemu_path: str,
    linux_kernel: Path,
    initramfs: Path,
    arceos_image: Path,
) -> tuple[list[str], list[str]]:
    base = qemu_base_args(qemu_path)
    linux_argv = base + [
        "-kernel",
        str(linux_kernel),
        "-initrd",
        str(initramfs),
        "-append",
        "console=ttyAMA0 rdinit=/init",
    ]
    arceos_argv = base + ["-kernel", str(arceos_image)]
    return linux_argv, arceos_argv


def write_csv(path: Path, columns: list[str], rows: list[dict]) -> None:
    with open(path, "w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=columns)
        writer.writeheader()
        for row in rows:
            writer.writerow({column: row.get(column, "") for column in columns})


def write_trend_svg(
    path: Path, results: list[RoundResult], linux_label: str = "Linux"
) -> None:
    width, height = 960, 480
    left, right, top, bottom = 70, 24, 44, 52
    plot_w = width - left - right
    plot_h = height - top - bottom
    colors = {"linux": "#d62728", "arceos": "#1f77b4"}
    labels = {"linux": linux_label, "arceos": "ArceOS"}
    series: dict[str, list[tuple[float, float]]] = {}
    max_t = 0.0
    max_mib = 0.0
    for side in ("linux", "arceos"):
        ok_rounds = [r for r in results if r.side == side and r.ok]
        by_index: dict[int, list[int]] = {}
        t_by_index: dict[int, float] = {}
        for result in ok_rounds:
            for sample in result.samples:
                if sample.get("phase") != "steady" or not sample.get("ok"):
                    continue
                pss = sample.get("pss_kb")
                t_rel = sample.get("t_rel_s")
                index = sample.get("sample_index")
                if not isinstance(pss, int) or not isinstance(t_rel, (int, float)):
                    continue
                by_index.setdefault(int(index), []).append(pss)
                t_by_index[int(index)] = max(t_by_index.get(int(index), 0.0), float(t_rel))
        points: list[tuple[float, float]] = []
        for index in sorted(by_index):
            median_kb = statistics.median(by_index[index])
            mib = median_kb / 1024.0
            points.append((t_by_index[index], mib))
            max_t = max(max_t, t_by_index[index])
            max_mib = max(max_mib, mib)
        series[side] = points
    if max_t <= 0:
        max_t = 1.0
    if max_mib <= 0:
        max_mib = 1.0
    y_max = max_mib * 1.1

    def x_pos(t: float) -> float:
        return left + plot_w * (t / max_t)

    def y_pos(mib: float) -> float:
        return top + plot_h * (1.0 - mib / y_max)

    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}">',
        '<rect width="100%" height="100%" fill="#ffffff"/>',
        f'<text x="{left}" y="26" font-family="sans-serif" font-size="16" '
        f'fill="#111111">Steady-state QEMU PSS trend (median across valid rounds)</text>',
        f'<line x1="{left}" y1="{top}" x2="{left}" y2="{top + plot_h}" '
        f'stroke="#333333" stroke-width="1"/>',
        f'<line x1="{left}" y1="{top + plot_h}" x2="{left + plot_w}" '
        f'y2="{top + plot_h}" stroke="#333333" stroke-width="1"/>',
    ]
    for tick in range(6):
        fraction = tick / 5.0
        y = top + plot_h * (1.0 - fraction)
        mib = y_max * fraction
        parts.append(
            f'<line x1="{left}" y1="{y:.1f}" x2="{left + plot_w}" y2="{y:.1f}" '
            f'stroke="#dddddd" stroke-width="1"/>'
        )
        parts.append(
            f'<text x="{left - 8}" y="{y + 4:.1f}" text-anchor="end" '
            f'font-family="sans-serif" font-size="11" fill="#333333">{mib:.1f}</text>'
        )
    parts.append(
        f'<text x="16" y="{top + plot_h / 2:.1f}" transform="rotate(-90 16 '
        f'{top + plot_h / 2:.1f})" text-anchor="middle" font-family="sans-serif" '
        f'font-size="12" fill="#333333">PSS (MiB)</text>'
    )
    for tick in range(6):
        fraction = tick / 5.0
        t = max_t * fraction
        x = left + plot_w * fraction
        parts.append(
            f'<text x="{x:.1f}" y="{top + plot_h + 18}" text-anchor="middle" '
            f'font-family="sans-serif" font-size="11" fill="#333333">{t:.0f}</text>'
        )
    parts.append(
        f'<text x="{left + plot_w / 2:.1f}" y="{height - 12}" text-anchor="middle" '
        f'font-family="sans-serif" font-size="12" fill="#333333">Steady elapsed time (s)</text>'
    )
    for index, side in enumerate(("linux", "arceos")):
        points = series[side]
        if points:
            coords = " ".join(f"{x_pos(t):.1f},{y_pos(mib):.1f}" for t, mib in points)
            parts.append(
                f'<polyline fill="none" stroke="{colors[side]}" stroke-width="2" '
                f'points="{coords}"/>'
            )
        legend_x = left + plot_w - 180
        legend_y = top + 6 + index * 18
        parts.append(
            f'<line x1="{legend_x}" y1="{legend_y}" x2="{legend_x + 24}" '
            f'y2="{legend_y}" stroke="{colors[side]}" stroke-width="2"/>'
        )
        parts.append(
            f'<text x="{legend_x + 32}" y="{legend_y + 4}" font-family="sans-serif" '
            f'font-size="12" fill="#111111">{labels[side]}</text>'
        )
    parts.append("</svg>")
    path.write_text("\n".join(parts) + "\n", encoding="utf-8")


def format_mib(value_kb: float | int | None) -> str:
    if value_kb is None:
        return "n/a"
    return f"{value_kb / 1024.0:.3f}"


def build_report(
    cfg: RunConfig,
    results: list[RoundResult],
    side_summary: dict,
    gate: dict,
    daemon_info: dict,
    smem_info: dict,
) -> str:
    lines: list[str] = []
    mode = "短跑自检（smoke，不产生正式结论）" if cfg.smoke else "正式测量"
    lines.append("# ArceOS 与 Linux 运行时内存基准汇总")
    lines.append("")
    lines.append(f"- 模式：{mode}")
    lines.append(f"- 生成时间：{daemon_info.get('finished_at', '')}")
    lines.append(f"- QEMU：`{daemon_info.get('qemu_path', '')}`（{daemon_info.get('qemu_version', '')}）")
    if daemon_info.get("qemu_version_warning"):
        lines.append(f"- QEMU 版本提示：{daemon_info['qemu_version_warning']}")
    lines.append(f"- Linux 内核：`{daemon_info.get('linux_kernel', '')}`")
    lines.append(f"- ArceOS 镜像：`{daemon_info.get('arceos_image', '')}`")
    lines.append(f"- 工作集：{WORK_BYTES} 字节，{PASSES} 轮批处理；请求间隔 {cfg.request_interval}s")
    lines.append(
        f"- 轮次：{cfg.rounds}；无请求空闲 {cfg.idle_secs}s；预热 {cfg.warmup_secs}s；"
        f"稳定 {cfg.steady_secs}s；采样间隔 {cfg.sample_interval}s；ACK 超时 {cfg.ack_timeout:g}s"
    )
    lines.append(
        "- 判定阈值：20 × ArceOS 中位整数 PSS 总和 ≤ 17 × Linux 中位整数 PSS 总和"
        f"（等价于 {THRESHOLD_PERCENT:g}% 未舍入提升；浮点仅展示）"
    )
    lines.append("")
    if cfg.smoke:
        lines.append(
            "> 本次为短跑自检，只验证构建、协议、采样与统计链路，"
            "不构成 15% 阈值的正式通过或失败结论。"
        )
        lines.append("")
    lines.append("## 判定")
    lines.append("")
    if cfg.smoke:
        lines.append(f"- 自检状态：{'通过' if daemon_info.get('all_rounds_ok') else '失败'}")
    else:
        lines.append(f"- 结论：{'通过' if gate.get('passed') else '未通过'}（{gate.get('verdict')}）")
    improvement = gate.get("improvement_percent")
    lines.append(
        f"- 各端 {cfg.rounds} 轮均值的中位数：Linux "
        f"{format_mib(side_summary['linux']['median_round_mean_kb'])} MiB，"
        f"ArceOS {format_mib(side_summary['arceos']['median_round_mean_kb'])} MiB"
    )
    if improvement is None:
        lines.append("- 稳态 PSS 降低比例：n/a（数据不足）")
    else:
        lines.append(f"- 稳态 PSS 降低比例：{improvement:.6f}%（阈值 {THRESHOLD_PERCENT}%）")
    for reason in gate.get("reasons", []):
        lines.append(f"- 说明：{reason}")
    for result in results:
        if result.retry_reason:
            lines.append(
                f"- {display_side(result.side)} 第 {result.round_index} 轮已重测一次，"
                f"首次测量未计入统计。原因：{result.retry_reason}"
            )
    lines.append("")
    lines.append("## 各轮稳态统计")
    lines.append("")
    lines.append("| 端 | 轮次 | 启动 s | 稳态样本数 | 稳态任务数 | 均值 MiB | P95 MiB | 峰值 MiB | 结果 |")
    lines.append("| --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    for side in ("linux", "arceos"):
        display = "Linux" if side == "linux" else "ArceOS"
        entries = {entry["round"]: entry for entry in side_summary[side]["rounds"]}
        for result in [r for r in results if r.side == side]:
            entry = entries.get(result.round_index)
            if entry is None:
                lines.append(
                    f"| {display} | {result.round_index} | n/a | n/a | n/a | n/a | n/a | n/a | "
                    f"失败：{result.error or '未知错误'} |"
                )
                continue
            lines.append(
                f"| {display} | {result.round_index} | "
                f"{entry['boot_seconds'] if entry['boot_seconds'] is not None else 'n/a'} | "
                f"{entry['sample_count']} | {entry['task_count']} | "
                f"{format_mib(entry['mean_kb'])} | {format_mib(entry['p95_kb'])} | "
                f"{format_mib(entry['peak_kb'])} | 有效 |"
            )
    lines.append("")
    lines.append("## 各轮空闲（无请求）统计")
    lines.append("")
    lines.append("| 端 | 轮次 | 空闲样本数 | 均值 MiB | P95 MiB | 峰值 MiB |")
    lines.append("| --- | --- | --- | --- | --- | --- |")
    for side in ("linux", "arceos"):
        display = "Linux" if side == "linux" else "ArceOS"
        entries = {entry["round"]: entry for entry in side_summary[side]["rounds"]}
        for result in [r for r in results if r.side == side]:
            entry = entries.get(result.round_index)
            if entry is None:
                lines.append(f"| {display} | {result.round_index} | n/a | n/a | n/a | n/a |")
                continue
            lines.append(
                f"| {display} | {result.round_index} | {entry['idle_sample_count']} | "
                f"{format_mib(entry['idle_mean_kb'])} | {format_mib(entry['idle_p95_kb'])} | "
                f"{format_mib(entry['idle_peak_kb'])} |"
            )
    lines.append("")
    lines.append("## 聚合")
    lines.append("")
    lines.append("| 端 | 有效轮数 | 各轮均值（MiB） | 中位数（MiB） |")
    lines.append("| --- | --- | --- | --- |")
    for side in ("linux", "arceos"):
        display = "Linux" if side == "linux" else "ArceOS"
        summary = side_summary[side]
        means = ", ".join(format_mib(entry["mean_kb"]) for entry in summary["rounds"]) or "n/a"
        lines.append(
            f"| {display} | {len(summary['rounds'])} | {means} | "
            f"{format_mib(summary['median_round_mean_kb'])} |"
        )
    lines.append("")
    lines.append("## smem 独立抽查")
    lines.append("")
    lines.append(
        f"- 配置：`{smem_info.get('path') or '未指定'}`；可用性：{'可用' if smem_info.get('available') else '不可用'}"
        f"（{smem_info.get('reason', '')}）"
    )
    for check in [c for r in results for c in r.smem_checks]:
        side_display = "Linux" if check.get("side") == "linux" else "ArceOS"
        smem_values = check.get("smem") or {}
        rollup_values = check.get("rollup") or {}
        parts = [
            f"- {side_display} 第 {check.get('round')} 轮 PID {check.get('pid')}："
            f"状态 {check.get('status')}"
        ]
        if smem_values.get("pss_kb") is not None:
            parts.append(f"smem PSS {smem_values['pss_kb']} kB")
        if rollup_values.get("pss_kb") is not None:
            parts.append(f"同期 rollup PSS {rollup_values['pss_kb']} kB")
        if check.get("delta_pss_kb") is not None:
            parts.append(f"差值 {check['delta_pss_kb']} kB")
        if check.get("reason"):
            parts.append(check["reason"])
        lines.append("，".join(parts))
    if not [c for r in results for c in r.smem_checks]:
        lines.append("- 本次运行没有可用的 smem 抽查记录。")

    return "\n".join(lines) + "\n"


def _run_benchmark(
    linux_kernel_arg: Path,
    output_arg: Path,
    smem_arg: Path | None,
    smoke: bool,
    high_load: bool,
    *,
    progress: Progress,
) -> int:
    cfg = smoke_config(high_load) if smoke else formal_config(high_load)
    output = output_arg.expanduser().resolve()
    if output.exists():
        raise HarnessError(
            f"output directory already exists: {output}; choose a new directory"
        )
    linux_kernel = linux_kernel_arg.expanduser().resolve()
    if not linux_kernel.is_file():
        raise HarnessError(f"Linux kernel image not found: {linux_kernel}")
    qemu_path, qemu_version = resolve_qemu()
    qemu_warning = qemu_version_warning(qemu_version)
    smem_path: Path | None = None
    if smem_arg is not None:
        smem_path = smem_arg.expanduser()
        if not smem_path.is_absolute():
            smem_path = (Path.cwd() / smem_path).resolve()
    smem_available, smem_reason = probe_smem(smem_path)

    output.mkdir(parents=True)
    (output / "serial").mkdir()
    (output / "logs").mkdir()
    progress.host(f"输出目录：{output}")
    progress.host(f"QEMU：{qemu_path}（{qemu_version}）")
    if qemu_warning:
        progress.warning(qemu_warning)

    arceos_image, arceos_commands = build_arceos_guest(output, progress)
    linux_init, linux_commands = build_linux_init(output, progress)
    initramfs = output / "linux-initramfs.cpio.gz"
    progress.host(f"打包 Linux initramfs：{initramfs}")
    build_initramfs(linux_init, initramfs)
    progress.host(f"ArceOS 镜像：{arceos_image}")

    linux_argv, arceos_argv = build_guest_argvs(
        qemu_path, linux_kernel, initramfs, arceos_image
    )
    base_args = qemu_base_args(qemu_path)
    reproduce = [
        "python3",
        str(Path(__file__).resolve()),
        "--linux-kernel",
        str(linux_kernel),
        "--output",
        str(output),
    ]
    if smem_path is not None:
        reproduce.extend(["--smem", str(smem_path)])
    if smoke:
        reproduce.append("--smoke")
    if high_load:
        reproduce.append("--high-load")
    all_commands = [
        *arceos_commands,
        *linux_commands,
        reproduce,
        linux_argv,
        arceos_argv,
    ]
    (output / "commands.txt").write_text(
        "\n".join(" ".join(shlex.quote(part) for part in command) for command in all_commands)
        + "\n",
        encoding="utf-8",
    )

    hashes = {
        "linux_kernel": str(linux_kernel),
        "linux_kernel_sha256": sha256_file(linux_kernel),
        "linux_init": str(linux_init),
        "linux_init_sha256": sha256_file(linux_init),
        "linux_initramfs": str(initramfs),
        "linux_initramfs_sha256": sha256_file(initramfs),
        "arceos_image": str(arceos_image),
        "arceos_image_sha256": sha256_file(arceos_image),
        "guest_source": str(GUEST_SOURCE),
        "guest_source_sha256": sha256_file(GUEST_SOURCE),
        "arceos_build_config": str(ARCEOS_BUILD_CONFIG),
    }
    (output / "image-hashes.txt").write_text(
        "\n".join(
            f"{hashes[key]}  {hashes[path_key]}"
            for path_key, key in (
                ("linux_kernel", "linux_kernel_sha256"),
                ("linux_init", "linux_init_sha256"),
                ("linux_initramfs", "linux_initramfs_sha256"),
                ("arceos_image", "arceos_image_sha256"),
                ("guest_source", "guest_source_sha256"),
            )
        )
        + "\n",
        encoding="utf-8",
    )
    config_payload = {
        "config": dataclasses.asdict(cfg),
        "smoke": cfg.smoke,
        "high_load": high_load,
        "work_bytes": WORK_BYTES,
        "passes": PASSES,
        "threshold_percent": THRESHOLD_PERCENT,
        "qemu_path": qemu_path,
        "qemu_version": qemu_version,
        "qemu_version_warning": qemu_warning,
        "qemu_base_args": base_args,
        "linux_argv": linux_argv,
        "arceos_argv": arceos_argv,
        "smem_path": str(smem_path) if smem_path else None,
        "smem_available": smem_available,
        "smem_reason": smem_reason,
        "platform": platform.platform(),
        "python_version": sys.version.split()[0],
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "hashes": hashes,
    }
    (output / "config.json").write_text(
        json.dumps(config_payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )

    results: list[RoundResult] = []
    sampling_retries: list[dict] = []
    for round_index in range(1, cfg.rounds + 1):
        order = ("linux", "arceos") if round_index % 2 == 1 else ("arceos", "linux")
        stop_rounds = False
        for side in order:
            argv = linux_argv if side == "linux" else arceos_argv
            progress.host(
                f"第 {round_index}/{cfg.rounds} 轮 · {display_side(side)} · 开始"
            )

            def run_attempt(serial_path: Path) -> RoundResult:
                return run_guest_instance(
                    side,
                    round_index,
                    argv,
                    serial_path,
                    cfg,
                    smem_path=smem_path,
                    smem_available=smem_available,
                    progress=progress,
                )

            result, retries = run_round_with_sampling_retry(
                side,
                round_index,
                output,
                cfg,
                run_attempt,
                progress=progress,
            )
            sampling_retries.extend(retries)
            results.append(result)
            if result.ok:
                boot_text = (
                    f"{result.boot_seconds:.1f}s"
                    if result.boot_seconds is not None
                    else "n/a"
                )
                steady_samples = [
                    sample
                    for sample in result.samples
                    if sample.get("phase") == "steady"
                ]
                try:
                    steady_mean = format_mib(
                        compute_phase_stats(steady_samples).mean_kb
                    )
                except ValueError:
                    steady_mean = "n/a"
                progress.host(
                    f"第 {round_index}/{cfg.rounds} 轮 · {display_side(side)} · 通过："
                    f"启动 {boot_text}，稳态均值 {steady_mean} MiB，"
                    f"任务 {len(result.tasks)}，BYE {result.bye_count}"
                )
            else:
                progress.error(
                    f"第 {round_index}/{cfg.rounds} 轮 · {display_side(side)} · "
                    f"失败：{result.error}"
                )
            if not result.ok:
                stop_rounds = True
                break
        if stop_rounds:
            progress.host("检测到轮次失败，停止后续轮次")
            break

    sample_rows = [sample for result in results for sample in result.samples]
    task_rows = [task for result in results for task in result.tasks]
    write_csv(output / "raw_samples.csv", SAMPLE_COLUMNS, sample_rows)
    write_csv(output / "raw_tasks.csv", TASK_COLUMNS, task_rows)
    with open(output / "smem_checks.jsonl", "w", encoding="utf-8") as handle:
        for result in results:
            for check in result.smem_checks:
                handle.write(json.dumps(check, ensure_ascii=False) + "\n")

    side_summary: dict[str, dict] = {}
    for side in ("linux", "arceos"):
        entries: list[dict] = []
        for result in sorted(
            (r for r in results if r.side == side and r.ok), key=lambda item: item.round_index
        ):
            steady_samples = [s for s in result.samples if s.get("phase") == "steady"]
            idle_samples = [s for s in result.samples if s.get("phase") == "idle"]
            stats = compute_phase_stats(steady_samples)
            idle_stats = compute_phase_stats(idle_samples)
            steady_tasks = [
                task for task in result.tasks if task.get("phase") == "steady"
            ]
            entries.append(
                {
                    "round": result.round_index,
                    "mean_kb": stats.mean_kb,
                    "p95_kb": stats.p95_kb,
                    "peak_kb": stats.peak_kb,
                    "sum_kb": stats.total_kb,
                    "boot_seconds": (
                        round(result.boot_seconds, 3)
                        if result.boot_seconds is not None
                        else None
                    ),
                    "sample_count": len(steady_samples),
                    "task_count": len(steady_tasks),
                    "idle_sample_count": len(idle_samples),
                    "idle_mean_kb": idle_stats.mean_kb,
                    "idle_p95_kb": idle_stats.p95_kb,
                    "idle_peak_kb": idle_stats.peak_kb,
                }
            )
        side_summary[side] = {
            "rounds": entries,
            "median_round_mean_kb": (
                statistics.median(entry["mean_kb"] for entry in entries)
                if entries
                else None
            ),
        }
    linux_sums = [entry["sum_kb"] for entry in side_summary["linux"]["rounds"]]
    arceos_sums = [entry["sum_kb"] for entry in side_summary["arceos"]["rounds"]]
    gate = evaluate_gate(
        linux_sums,
        arceos_sums,
        required_rounds=FORMAL_ROUNDS if not cfg.smoke else cfg.rounds,
        smoke=cfg.smoke,
    )
    all_rounds_ok = len(results) == 2 * cfg.rounds and all(r.ok for r in results)
    if cfg.smoke:
        status = "smoke-ok" if all_rounds_ok else "smoke-failed"
        exit_code = 0 if all_rounds_ok else 1
    else:
        formal_pass = bool(gate.get("passed")) and all_rounds_ok
        status = "passed" if formal_pass else "failed"
        exit_code = 0 if formal_pass else 1

    daemon_info = {
        "finished_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "qemu_path": qemu_path,
        "qemu_version": qemu_version,
        "qemu_version_warning": qemu_warning,
        "linux_kernel": str(linux_kernel),
        "arceos_image": str(arceos_image),
        "all_rounds_ok": all_rounds_ok,
        "status": status,
        "exit_code": exit_code,
    }
    smem_info = {
        "path": str(smem_path) if smem_path else None,
        "available": smem_available,
        "reason": smem_reason,
    }
    summary_payload = {
        "status": status,
        "exit_code": exit_code,
        "all_rounds_ok": all_rounds_ok,
        "config": dataclasses.asdict(cfg),
        "gate": gate,
        "sides": side_summary,
        "sampling_retries": sampling_retries,
        "results": [
            {
                "side": result.side,
                "round": result.round_index,
                "ok": result.ok,
                "error": result.error,
                "boot_seconds": result.boot_seconds,
                "bye_count": result.bye_count,
                "cleanup_status": result.cleanup_status,
                "serial_path": result.serial_path,
                "sample_count": len(result.samples),
                "task_count": len(result.tasks),
                "smem_checks": result.smem_checks,
                "retry_count": result.retry_count,
                "retry_reason": result.retry_reason,
            }
            for result in results
        ],
        "smem": smem_info,
        "hashes": hashes,
        "qemu_path": qemu_path,
        "qemu_version": qemu_version,
        "qemu_version_warning": qemu_warning,
        "linux_argv": linux_argv,
        "arceos_argv": arceos_argv,
        "finished_at": daemon_info["finished_at"],
    }
    (output / "summary.json").write_text(
        json.dumps(summary_payload, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    write_trend_svg(output / "trend.svg", results)
    report = build_report(cfg, results, side_summary, gate, daemon_info, smem_info)
    (output / "report.md").write_text(report, encoding="utf-8")
    progress.host(
        f"报告：{output / 'report.md'}；状态：{status}（退出码 {exit_code}）"
    )
    print(report)
    return exit_code


def run_benchmark(
    linux_kernel_arg: Path,
    output_arg: Path,
    smem_arg: Path | None,
    smoke: bool,
    high_load: bool,
    *,
    quiet: bool = False,
) -> int:
    with Progress(enabled=not quiet) as progress:
        return _run_benchmark(
            linux_kernel_arg,
            output_arg,
            smem_arg,
            smoke,
            high_load,
            progress=progress,
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--linux-kernel",
        required=True,
        type=Path,
        help="AArch64 Linux kernel image (for example linux-qemu)",
    )
    parser.add_argument(
        "--output",
        required=True,
        type=Path,
        help="new output directory; existing directories are never overwritten",
    )
    parser.add_argument(
        "--smem",
        type=Path,
        default=None,
        help="optional smem executable for independent PSS spot checks",
    )
    parser.add_argument(
        "--smoke",
        action="store_true",
        help="short self-check run that never issues a formal verdict",
    )
    parser.add_argument(
        "--high-load",
        action="store_true",
        help="send four requests per second instead of one",
    )
    parser.add_argument(
        "--quiet",
        action="store_true",
        help="suppress real-time progress on stderr (errors are still reported)",
    )
    args = parser.parse_args(argv)
    try:
        return run_benchmark(
            args.linux_kernel,
            args.output,
            args.smem,
            args.smoke,
            args.high_load,
            quiet=args.quiet,
        )
    except HarnessError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
