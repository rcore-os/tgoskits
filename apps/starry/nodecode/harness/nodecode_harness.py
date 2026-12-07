#!/usr/bin/env python3
"""Drive the upstream Nodecode release through its real gateway and RPC client.

The same script runs on Linux and inside the StarryOS guest.  It only replaces
the model endpoint: a loopback OpenAI-completions fixture returns one `eval`
tool call and then a final answer.  Nodecode, the working tree, the shell and
git are real.

The run is split into two gateway lifetimes:

1. start `nodecode serve` on a fresh store, wait for the process-published
   endpoint, probe `/healthz`, run one RPC turn, and verify the working tree;
2. stop the gateway, restart it on the same store and home, and replay the
   finished session through `nodecode rpc SESSION-ID`.

Any failure exits non-zero and prints `TEST FAILED`; only a complete run prints
`TEST PASSED`.
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from pathlib import Path

VERSION = "0.1.22+e25449a46"
PROMPT = "HARNESS-TASK: update the tracked file, create a file, search and run a shell"
TASK_MARKER = "HARNESS-TASK"
SHELL_MARKER = "shell-ok"
SHELL_EXIT = "[exit 7]"
SEARCH_OUTPUT = "2:needle"
ADDED_LINE = "added-by-eval"
CREATED_TEXT = "created-by-eval\n"
EXPECTED_TRACKED = "alpha\nneedle\nnew-line\nadded-by-eval\n"
TOOL_RESULT_MARKERS = (
    SHELL_MARKER,
    SHELL_EXIT,
    SEARCH_OUTPUT,
    "+new-line",
    f"+{ADDED_LINE}",
    "-old-line",
    "TIMEOUT:",
    "STATE:",
    "[timed out after 1 s",
)

EVAL_FORM = r"""(progn
  (assert (probe-file (merge-pathnames "src/src/package.lisp"
                                       (uiop:pathname-directory-pathname
                                        sb-ext:*runtime-pathname*))))
  (write-file "tracked.txt"
              (concatenate 'string
                           (uiop:read-file-string "tracked.txt")
                           (format nil "added-by-eval~%")))
  (edit "tracked.txt" "old-line" "new-line")
  (write-file "created.txt" (format nil "created-by-eval~%"))
  (let* ((search (sh "grep -n needle tracked.txt"))
         (shell (sh "sh -c 'printf shell-ok; exit 7'"))
         (diff (sh "git diff -- tracked.txt"))
         (timeout-file "nodecode-timeout-child.pid")
         (timeout-output
           (sh (format nil "sh -c 'sleep 600 & echo $! > ~a; wait'" timeout-file)
               :timeout 1))
         (timeout-pid
           (parse-integer (uiop:read-file-string timeout-file) :junk-allowed t))
         (timeout-state
           (sh (format nil "if [ -r /proc/~d/stat ]; then awk '{print $3}' /proc/~d/stat; else echo gone; fi"
                       timeout-pid timeout-pid)))
         (tty
           (sh "sh -c 'if ( : < /dev/tty ) 2>/dev/null; then echo TTY-OPEN; else echo TTY-CLOSED; fi'")))
    (assert (and (integerp timeout-pid) (plusp timeout-pid)))
    (ignore-errors (delete-file timeout-file))
    (format nil "SEARCH:~%~a~%SHELL:~%~a~%DIFF:~%~a~%TIMEOUT:~%~a~%STATE: ~a~%TTY: ~a"
            search shell diff timeout-output timeout-state tty)))"""


class HarnessError(RuntimeError):
    pass


def log(message: str) -> None:
    print(f"[nodecode-harness] {message}", flush=True)


def fail(message: str) -> None:
    raise HarnessError(message)


def handle_sigterm(_signum, _frame) -> None:
    """Turn SIGTERM into an exception so main's finally still stops children."""
    raise HarnessError("terminated by SIGTERM")


def read_text(path: Path) -> str:
    try:
        # read_text() translates CRLF to LF; the harness compares exact file
        # bytes, so decode the raw bytes instead.
        return path.read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return ""


def tail(text: str, lines: int = 40) -> str:
    return "\n".join(text.splitlines()[-lines:])


class Fixture:
    """Loopback OpenAI-completions endpoint with a deterministic two-round answer."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.requests: list[dict] = []
        self.agent_requests: list[dict] = []
        self.sent_tool = False
        self.sent_final = False
        self.tool_result_seen = False
        self.missing_tool_result = False
        self.started = False
        self.lock = threading.Lock()
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), self._handler())
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def start(self) -> int:
        self.thread.start()
        self.started = True
        return int(self.server.server_port)

    def stop(self) -> None:
        if self.started:
            self.started = False
            self.server.shutdown()
        self.server.server_close()

    def write_requests(self) -> None:
        (self.root / "requests.json").write_text(
            json.dumps(self.requests, indent=2), encoding="utf-8"
        )

    @staticmethod
    def _messages_text(body: dict) -> str:
        parts = []
        for message in body.get("messages", []):
            content = message.get("content")
            if isinstance(content, str):
                parts.append(content)
            elif isinstance(content, list):
                for item in content:
                    if isinstance(item, dict) and isinstance(item.get("text"), str):
                        parts.append(item["text"])
        return "\n".join(parts)

    @staticmethod
    def _has_eval_tool(body: dict) -> bool:
        for tool in body.get("tools", []) or []:
            function = tool.get("function") if isinstance(tool, dict) else None
            if isinstance(function, dict) and function.get("name") == "eval":
                return True
        return False

    @staticmethod
    def _content_text(content) -> str:
        if isinstance(content, str):
            return content
        if isinstance(content, list):
            parts = []
            for item in content:
                if isinstance(item, dict) and isinstance(item.get("text"), str):
                    parts.append(item["text"])
            return "\n".join(parts)
        return ""

    @classmethod
    def _eval_tool_result(cls, body: dict) -> str | None:
        saw_call = False
        for message in body.get("messages", []) or []:
            if not isinstance(message, dict):
                continue
            role = message.get("role")
            if role == "assistant":
                for call in message.get("tool_calls", []) or []:
                    if not isinstance(call, dict):
                        continue
                    function = call.get("function") or {}
                    if call.get("id") == "call-eval-1" and function.get("name") == "eval":
                        saw_call = True
                continue
            if role != "tool" or message.get("tool_call_id") != "call-eval-1":
                continue
            if not saw_call:
                continue
            text = cls._content_text(message.get("content"))
            if text:
                return text
        return None

    def _handler(self):
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args) -> None:
                pass

            def _send_json(self, payload: dict) -> None:
                data = json.dumps(payload).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:
                self._send_json({"data": [{"id": "nodecode-fixture"}]})

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw)
                except json.JSONDecodeError:
                    body = {}

                with fixture.lock:
                    fixture.requests.append(body)
                    fixture.write_requests()
                    agent = fixture._has_eval_tool(body) and TASK_MARKER in fixture._messages_text(body)
                    if agent:
                        fixture.agent_requests.append(body)
                        if not fixture.sent_tool:
                            fixture.sent_tool = True
                            delta = {
                                "role": "assistant",
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": "call-eval-1",
                                        "type": "function",
                                        "function": {
                                            "name": "eval",
                                            "arguments": json.dumps(
                                                {"form": EVAL_FORM, "yield_time_ms": 120000}
                                            ),
                                        },
                                    }
                                ],
                            }
                            finish = "tool_calls"
                        else:
                            tool_result = fixture._eval_tool_result(body)
                            if tool_result is None or not all(
                                marker in tool_result for marker in TOOL_RESULT_MARKERS
                            ):
                                fixture.missing_tool_result = True
                                delta = {
                                    "role": "assistant",
                                    "content": "fixture: eval tool result missing",
                                }
                            else:
                                fixture.tool_result_seen = True
                                fixture.sent_final = True
                                delta = {
                                    "role": "assistant",
                                    "content": "workspace proof ok",
                                }
                            finish = "stop"
                    else:
                        delta = {"role": "assistant", "content": "fixture"}
                        finish = "stop"
                    index = len(fixture.agent_requests)

                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.end_headers()
                chunk = {
                    "id": f"fixture-{index}",
                    "object": "chat.completion.chunk",
                    "model": "nodecode-fixture",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                }
                usage = {
                    "id": f"fixture-{index}",
                    "object": "chat.completion.chunk",
                    "model": "nodecode-fixture",
                    "choices": [],
                    "usage": {"prompt_tokens": 32, "completion_tokens": 8, "total_tokens": 40},
                }
                try:
                    self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                    self.wfile.write(f"data: {json.dumps(usage)}\n\n".encode())
                    self.wfile.write(b"data: [DONE]\n\n")
                    self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError):
                    pass
                self.close_connection = True

        return Handler


class Rpc:
    def __init__(self, binary: Path, store: Path, workspace: Path, env: dict, log_path: Path,
                 session_id: str | None = None) -> None:
        command = [str(binary), "--pristine", "rpc"]
        if session_id:
            command.append(session_id)
        command += ["--store", str(store)]
        self.log_path = log_path
        self.log_file = log_path.open("wb")
        self.frames: list[dict] = []
        self.cond = threading.Condition()
        self.eof = False
        self.error: str | None = None
        self.proc = subprocess.Popen(
            command,
            cwd=str(workspace),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log_file,
            text=True,
            bufsize=1,
        )
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self) -> None:
        error = None
        try:
            assert self.proc.stdout is not None
            for line in self.proc.stdout:
                line = line.strip()
                if not line:
                    continue
                try:
                    frame = json.loads(line)
                except json.JSONDecodeError as exc:
                    error = f"invalid RPC JSON: {line[:200]!r} ({exc})"
                    break
                with self.cond:
                    self.frames.append(frame)
                    self.cond.notify_all()
        except Exception as exc:
            error = f"RPC reader failed: {exc}"
        finally:
            with self.cond:
                self.error = error
                self.eof = True
                self.cond.notify_all()

    def send(self, command: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(command) + "\n")
        self.proc.stdin.flush()

    def wait_for(self, predicate, deadline: float, description: str, start: int = 0) -> tuple[int, dict]:
        """Return the next frame matching PREDICATE before DEADLINE.

        DEADLINE is absolute monotonic time.  It is checked before scanning
        buffered frames and again before returning a match, so a match that
        was already buffered when the deadline expired fails instead of
        extending the wait.
        """
        index = start
        with self.cond:
            while True:
                if time.monotonic() >= deadline:
                    fail(f"deadline passed while waiting for {description}")
                while index < len(self.frames):
                    frame = self.frames[index]
                    index += 1
                    if predicate(frame):
                        if time.monotonic() >= deadline:
                            fail(f"deadline passed while waiting for {description}")
                        return index, frame
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    fail(f"deadline passed while waiting for {description}")
                if self.eof:
                    detail = self.error or f"code {self.proc.poll()}"
                    fail(
                        f"rpc stream ended before {description}: {detail}\n"
                        f"{tail(read_text(self.log_path), 60)}"
                    )
                self.cond.wait(remaining)

    def wait_resumed(self, timeout: float) -> dict:
        def is_resumed(frame: dict) -> bool:
            kind = frame.get("payload", {}).get("type")
            return kind in ("session_stream_resumed", "sync_protocol_error")

        deadline = time.monotonic() + timeout
        _index, frame = self.wait_for(is_resumed, deadline, "session_stream_resumed")
        payload = frame.get("payload", {})
        if payload.get("type") == "sync_protocol_error":
            fail(f"rpc protocol error: {payload}")
        return payload

    def close(self) -> None:
        if self.proc.stdin and not self.proc.stdin.closed:
            self.proc.stdin.close()
        try:
            self.proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=10)
            fail(f"rpc did not exit within 30s\n{tail(read_text(self.log_path), 60)}")
        self.log_file.close()
        if self.proc.returncode != 0:
            fail(f"rpc exited with {self.proc.returncode}\n{tail(read_text(self.log_path), 60)}")

    def force_close(self) -> None:
        try:
            if self.proc.stdin and not self.proc.stdin.closed:
                self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)
        self.log_file.close()


def event_of(frame: dict) -> tuple[str | None, dict, str | None]:
    """Return (event type, event payload, turn id) for a session_stream_event."""
    payload = frame.get("payload", {})
    if payload.get("type") != "session_stream_event":
        return None, {}, None
    wrapped = payload.get("frame", {})
    event = wrapped.get("event", {})
    return event.get("type") or event.get("kind"), event.get("payload", {}) or {}, wrapped.get("turn_id")


def event_id_of(frame: dict) -> str | None:
    """Return the durable event id of a live or accumulated frame."""
    if isinstance(frame.get("event"), dict):
        event = frame["event"]
    else:
        payload = frame.get("payload", {})
        if payload.get("type") != "session_stream_event":
            return None
        event = payload.get("frame", {}).get("event", {})
    metadata = event.get("metadata", {}) or {}
    return metadata.get("event_id") or event.get("event_id") or event.get("id")


def frame_session_id(frame: dict) -> str | None:
    if isinstance(frame.get("event"), dict):
        return frame.get("session_id")
    payload = frame.get("payload", {})
    if payload.get("type") == "session_stream_event":
        wrapped = payload.get("frame", {})
        return wrapped.get("session_id") or payload.get("session_id")
    return frame.get("session_id")


def wait_turn(rpc: Rpc, turn_id: str, timeout: float) -> tuple[list[str], dict[str, str], str]:
    """Collect the eval results and durable event ids of TURN-ID.

    Only events whose turn id matches TURN-ID count.  The event id to result
    map lets the restart check compare the persisted content, not just the
    ids, so a replay that keeps the id and loses the result cannot pass.
    """
    results: list[str] = []
    tool_results: dict[str, str] = {}
    deadline = time.monotonic() + timeout
    start = 0
    while True:
        start, frame = rpc.wait_for(
            lambda candidate: candidate.get("payload", {}).get("type") == "session_stream_event",
            deadline,
            f"events for {turn_id}",
            start=start,
        )
        kind, payload, event_turn = event_of(frame)
        if event_turn != turn_id:
            continue
        if kind == "turn.tool_result" and payload.get("tool-name") == "eval":
            event_id = event_id_of(frame)
            if not event_id:
                fail(f"eval tool result for {turn_id} has no event_id")
            result = str(payload.get("result", ""))
            results.append(result)
            tool_results[event_id] = result
        elif kind in ("turn.failed", "turn.cancelled"):
            fail(f"{kind}: {json.dumps(payload)[:2000]}")
        elif kind == "turn.completed":
            event_id = event_id_of(frame)
            if not event_id:
                fail(f"turn.completed for {turn_id} has no event_id")
            if not results:
                fail(f"turn {turn_id} completed without an eval tool result")
            return results, tool_results, event_id


def wait_command_result(rpc: Rpc, timeout: float) -> tuple[str, str | None]:
    deadline = time.monotonic() + timeout
    _start, frame = rpc.wait_for(
        lambda candidate: candidate.get("payload", {}).get("type") == "gateway_turn_command_result",
        deadline,
        "gateway_turn_command_result",
    )
    payload = frame.get("payload", {})
    result = payload.get("result", {})
    status = result.get("status")
    if status != "accepted":
        fail(f"start_turn not accepted: {json.dumps(result)[:2000]}")
    response = result.get("response", {}) or {}
    return status, response.get("turn_id")


def run_checked(command: list[str], cwd: Path, env: dict, timeout: float = 60) -> str:
    proc = subprocess.run(command, cwd=str(cwd), env=env, capture_output=True, text=True, timeout=timeout)
    if proc.returncode != 0:
        fail(
            f"command failed ({proc.returncode}): {' '.join(command)}\n"
            f"stdout:\n{tail(proc.stdout)}\nstderr:\n{tail(proc.stderr)}"
        )
    return proc.stdout


def owner_pid_port(store: Path) -> tuple[int | None, int | None]:
    path = Path(str(store) + ".owner")
    try:
        data = json.loads(read_text(path))
    except (OSError, json.JSONDecodeError):
        return None, None
    pid = data.get("pid")
    port = data.get("port")
    return (pid if isinstance(pid, int) and pid > 0 else None,
            port if isinstance(port, int) and port > 0 else None)


def healthz(port: int, timeout: float = 5) -> dict:
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request("GET", "/healthz")
        response = connection.getresponse()
        body = response.read()
        if response.status != 200:
            fail(f"/healthz returned {response.status}: {body[:500]!r}")
        return json.loads(body)
    finally:
        connection.close()


def wait_healthz(port: int, timeout: float) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            body = healthz(port)
            if body.get("ok") is True:
                return body
            last = body
        except (OSError, http.client.HTTPException, json.JSONDecodeError) as error:
            last = error
        time.sleep(0.2)
    fail(f"/healthz not healthy within {timeout:.0f}s: {last}")


def wait_owner(proc: subprocess.Popen, store: Path, log_path: Path, timeout: float) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            fail(f"gateway exited with {proc.returncode}\n{tail(read_text(log_path), 60)}")
        pid, port = owner_pid_port(store)
        if pid == proc.pid and port:
            return port
        time.sleep(0.2)
    fail(f"gateway did not publish {store}.owner within {timeout:.0f}s\n{tail(read_text(log_path), 60)}")


def assert_gateway_owner(proc: subprocess.Popen, store: Path, port: int, phase: str) -> None:
    """Fail if the foreground gateway was replaced or died under the RPC."""
    if proc.poll() is not None:
        fail(f"{phase}: gateway process exited with {proc.returncode}")
    pid, owner_port = owner_pid_port(store)
    if pid != proc.pid or owner_port != port:
        fail(
            f"{phase}: gateway owner is pid={pid} port={owner_port}, "
            f"expected pid={proc.pid} port={port}"
        )
    body = healthz(port)
    if body.get("ok") is not True:
        fail(f"{phase}: /healthz is not healthy: {body}")


def stop_process(proc: subprocess.Popen | None, name: str, log_path: Path, timeout: float = 30) -> None:
    if proc is None:
        return
    if proc.poll() is not None:
        fail(
            f"{name} exited before the stop request with {proc.returncode}\n"
            f"{tail(read_text(log_path), 60)}"
        )
    proc.terminate()
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)
        fail(f"{name} did not stop within {timeout:.0f}s\n{tail(read_text(log_path), 60)}")
    if proc.returncode == -signal.SIGTERM:
        fail(
            f"{name} was terminated by SIGTERM instead of shutting down cleanly\n"
            f"{tail(read_text(log_path), 60)}"
        )
    if proc.returncode != 0:
        fail(f"{name} exited with {proc.returncode}\n{tail(read_text(log_path), 60)}")


def force_stop(proc: subprocess.Popen | None) -> None:
    """Best-effort cleanup used only after the test has already failed."""
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def wait_port_closed(port: int, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            connection.request("GET", "/healthz")
            connection.getresponse().read()
            connection.close()
        except (OSError, http.client.HTTPException):
            return
        time.sleep(0.2)
    fail(f"gateway endpoint 127.0.0.1:{port} still answers after stop")


def prepare_workspace(workspace: Path, env: dict) -> None:
    workspace.mkdir(parents=True, exist_ok=True)
    run_checked(["git", "init", "-q"], workspace, env)
    (workspace / "tracked.txt").write_text("alpha\nneedle\nold-line\n", encoding="utf-8")
    run_checked(["git", "add", "tracked.txt"], workspace, env)
    run_checked(
        ["git", "-c", "user.name=Nodecode Harness", "-c", "user.email=nodecode@example.invalid",
         "commit", "-qm", "baseline"],
        workspace,
        env,
    )


def verify_workspace(workspace: Path, env: dict, phase: str) -> None:
    marker = workspace / "nodecode-timeout-child.pid"
    if marker.exists():
        fail(f"{phase}: timeout marker {marker.name} was not removed")
    tracked = read_text(workspace / "tracked.txt")
    if tracked != EXPECTED_TRACKED:
        fail(f"{phase}: tracked.txt is {tracked!r}, expected {EXPECTED_TRACKED!r}")
    created = workspace / "created.txt"
    if not created.is_file() or read_text(created) != CREATED_TEXT:
        fail(f"{phase}: created.txt missing or wrong")
    diff = run_checked(["git", "diff", "--", "tracked.txt"], workspace, env)
    for expected in ("-old-line", "+new-line", f"+{ADDED_LINE}"):
        if expected not in diff:
            fail(f"{phase}: git diff lacks {expected!r}\n{diff}")
    status = run_checked(["git", "status", "--porcelain"], workspace, env)
    if " M tracked.txt" not in status:
        fail(f"{phase}: tracked.txt is not modified in git status\n{status}")
    if "?? created.txt" not in status:
        fail(f"{phase}: created.txt is not untracked in git status\n{status}")
    search = run_checked(["grep", "-n", "needle", "tracked.txt"], workspace, env)
    if SEARCH_OUTPUT not in search:
        fail(f"{phase}: grep output lacks {SEARCH_OUTPUT!r}: {search!r}")


def assert_tool_result(result: str) -> None:
    for expected in TOOL_RESULT_MARKERS:
        if expected not in result:
            fail(f"eval result lacks {expected!r}:\n{tail(result, 80)}")


def assert_timeout_result(result: str) -> None:
    if "[timed out after 1 s" not in result:
        fail(f"eval result lacks the sh timeout line:\n{tail(result, 80)}")
    state = None
    for line in result.splitlines():
        if line.startswith("STATE:"):
            state = line.split(":", 1)[1].strip()
            break
    if state not in ("gone", "Z"):
        fail(f"timed-out child is still alive: state={state!r}\n{tail(result, 80)}")


def assert_tty_result(result: str) -> None:
    if "TTY-CLOSED" not in result:
        fail(f"eval child still has a controlling tty:\n{tail(result, 80)}")


def replay_has_turn(
    frames: list[dict],
    session_id: str,
    turn_id: str,
    tool_results: dict[str, str],
    completed_event_id: str,
) -> bool:
    """Whether the replay carries the persisted ids and their exact results."""
    if not completed_event_id or not tool_results:
        return False
    saw_completed = False
    matched_tools: set[str] = set()
    for frame in frames:
        # Only accumulated frames are durable replay frames.  A live
        # session_stream_event from the new client is not evidence that the
        # first turn was persisted.
        if not isinstance(frame.get("event"), dict):
            continue
        if frame_session_id(frame) != session_id or frame.get("turn_id") != turn_id:
            continue
        kind = frame["event"].get("type") or frame["event"].get("kind")
        payload = frame["event"].get("payload", {}) or {}
        event_id = event_id_of(frame)
        if kind == "turn.completed" and event_id == completed_event_id:
            saw_completed = True
        elif (
            kind == "turn.tool_result"
            and payload.get("tool-name") == "eval"
            and event_id in tool_results
            and str(payload.get("result", "")) == tool_results[event_id]
        ):
            matched_tools.add(event_id)
    return saw_completed and set(tool_results) <= matched_tools


def assert_replay_turn(
    frames: list[dict],
    session_id: str,
    turn_id: str,
    tool_results: dict[str, str],
    completed_event_id: str,
) -> None:
    if replay_has_turn(frames, session_id, turn_id, tool_results, completed_event_id):
        return
    seen = []
    for frame in frames:
        if isinstance(frame.get("event"), dict) and frame.get("turn_id") == turn_id:
            kind = frame["event"].get("type")
            payload = frame["event"].get("payload", {}) or {}
            result = str(payload.get("result", ""))[:120] if kind == "turn.tool_result" else ""
            seen.append((frame.get("session_id"), event_id_of(frame), kind, result))
    expected = {event_id: result[:120] for event_id, result in tool_results.items()}
    fail(
        f"replay lacks persisted turn {turn_id} in {session_id}: "
        f"completed={completed_event_id}, tools={expected}, seen={seen[:20]}"
    )


def collect_replay_turn(
    rpc: Rpc,
    session_id: str,
    turn_id: str,
    tool_results: dict[str, str],
    completed_event_id: str,
    timeout: float,
) -> list[dict]:
    """Collect the session's replay through its final chunk, then assert it.

    The target events appearing in an early chunk is not enough: the final
    chunk is where the persisted replay for the session is complete.  A live
    frame or an early partial chunk must not make the check pass.
    """
    deadline = time.monotonic() + timeout
    frames: list[dict] = []
    start = 0
    detail = "no final replay chunk arrived"
    while True:
        try:
            start, frame = rpc.wait_for(
                lambda candidate: candidate.get("payload", {}).get("type") == "session_stream_resumed",
                deadline,
                "session_stream_resumed replay",
                start=start,
            )
        except HarnessError as error:
            detail = str(error)
            break
        payload = frame.get("payload", {})
        if payload.get("session_id") != session_id:
            continue
        frames.extend(payload.get("accumulated_frames", []) or [])
        if payload.get("replay_chunk_final"):
            assert_replay_turn(frames, session_id, turn_id, tool_results, completed_event_id)
            return frames
    fail(f"replay for {session_id} did not reach its final chunk: {detail}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="/opt/nodecode/nodecode")
    parser.add_argument("--root", default=None)
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"TEST FAILED: nodecode binary not found: {binary}", flush=True)
        return 1

    # --root names a parent directory, never the run directory itself: the
    # harness creates a fresh mkdtemp under it and never removes the parent.
    try:
        if args.root:
            parent = Path(args.root)
            if not parent.is_absolute():
                print("TEST FAILED: --root must be an absolute path", flush=True)
                return 1
            parent.mkdir(parents=True, exist_ok=True)
            root = Path(tempfile.mkdtemp(prefix="run-", dir=str(parent)))
        else:
            root = Path(tempfile.mkdtemp(prefix="nodecode-harness-"))
    except OSError as error:
        print(f"TEST FAILED: cannot create a run directory: {error}", flush=True)
        return 1

    home = root / "home"
    nodecode_home = root / "nc"
    cache = root / "cache"
    tmp = root / "tmp"
    workspace = root / "workspace"
    for directory in (home, nodecode_home, cache, tmp):
        directory.mkdir(parents=True, exist_ok=True)
    store = nodecode_home / "history.db"

    env = {
        "PATH": f"{binary.parent}:{os.environ.get('PATH', '/usr/local/bin:/usr/bin:/bin:/sbin')}",
        "HOME": str(home),
        "NODECODE_HOME": str(nodecode_home),
        "XDG_CACHE_HOME": str(cache),
        "TMPDIR": str(tmp),
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
        "TERM": "xterm-256color",
    }

    serve = None
    serve_log = root / "serve-1.log"
    rpc = None
    fixture = None
    signal.signal(signal.SIGTERM, handle_sigterm)
    try:
        fixture = Fixture(root)
        port = fixture.start()
        config = {
            "update": {"mode": "off"},
            "cache_warming": {"mode": "off"},
            "workspace": {"captures": False},
            "general": {"default_model": {"provider": "fixture", "model": "nodecode-fixture"}},
            "providers": {
                "fixture": {
                    "sdk": "openai-completions",
                    "api_key": "fixture-only",
                    "base_url": f"http://127.0.0.1:{port}/v1",
                    "request_max_retries": 0,
                    "stream_max_retries": 0,
                    "models": [{"id": "nodecode-fixture", "context_window": 32768}],
                }
            },
        }
        (nodecode_home / "config.jsonc").write_text(json.dumps(config, indent=2), encoding="utf-8")

        prepare_workspace(workspace, env)

        log(f"nodecode {VERSION} at {binary}")
        version = run_checked([str(binary), "--version"], workspace, env)
        if VERSION not in version:
            fail(f"--version lacks {VERSION}: {version!r}")
        log(f"version: {version.strip()}")

        help_text = run_checked([str(binary), "--help"], workspace, env)
        if "usage: nodecode" not in help_text or "serve [--store PATH]" not in help_text:
            fail("--help lacks the expected usage text")
        log("help: ok")

        log("starting gateway 1")
        serve = subprocess.Popen(
            [str(binary), "--pristine", "serve", "--store", str(store)],
            cwd=str(workspace),
            env=env,
            stdout=serve_log.open("wb"),
            stderr=subprocess.STDOUT,
        )
        gateway_port = wait_owner(serve, store, serve_log, timeout=240)
        body = wait_healthz(gateway_port, timeout=120)
        log(f"gateway 1 ready on 127.0.0.1:{gateway_port} pid={serve.pid} healthz={body}")

        log("starting rpc 1")
        rpc = Rpc(binary, store, workspace, env, root / "rpc-1.log")
        resumed = rpc.wait_resumed(timeout=120)
        session_id = resumed.get("session_id")
        if not session_id:
            fail(f"rpc resumed without a session id: {resumed}")
        assert_gateway_owner(serve, store, gateway_port, "after rpc 1 handshake")
        log(f"session {session_id}")
        rpc.send({"type": "start_turn", "request": {"prompt": PROMPT}})
        _status, turn_id = wait_command_result(rpc, timeout=120)
        if not turn_id:
            fail("start_turn result carries no turn id")
        log(f"turn {turn_id} accepted")
        results, tool_results, completed_event_id = wait_turn(rpc, turn_id, timeout=600)
        if not results:
            fail("turn completed without an eval tool result")
        for result in results:
            assert_tool_result(result)
            assert_timeout_result(result)
            assert_tty_result(result)
        log(f"eval tool result: {len(results)} result(s), shell exit and diff present")

        if not fixture.tool_result_seen:
            fail("the second model round did not carry the eval tool result for call-eval-1")
        if len(fixture.agent_requests) < 2:
            fail(f"expected at least two agent model rounds, saw {len(fixture.agent_requests)}")
        if not fixture.sent_tool or not fixture.sent_final:
            fail("fixture did not serve both the tool call and the final answer")
        log(f"model fixture: {len(fixture.agent_requests)} agent round(s)")

        verify_workspace(workspace, env, "after turn")
        log("workspace after turn: ok")

        assert_gateway_owner(serve, store, gateway_port, "before gateway 1 stop")
        rpc.close()
        rpc = None
        stop_process(serve, "gateway 1", serve_log)
        serve = None
        wait_port_closed(gateway_port, timeout=30)
        log("gateway 1 stopped")

        log("starting gateway 2 on the same store")
        serve_log = root / "serve-2.log"
        serve = subprocess.Popen(
            [str(binary), "--pristine", "serve", "--store", str(store)],
            cwd=str(workspace),
            env=env,
            stdout=serve_log.open("wb"),
            stderr=subprocess.STDOUT,
        )
        gateway_port = wait_owner(serve, store, serve_log, timeout=240)
        wait_healthz(gateway_port, timeout=120)
        log(f"gateway 2 ready on 127.0.0.1:{gateway_port} pid={serve.pid}")

        log("replaying the session")
        rpc = Rpc(binary, store, workspace, env, root / "rpc-2.log", session_id=session_id)
        rpc.wait_resumed(timeout=120)
        assert_gateway_owner(serve, store, gateway_port, "after replay handshake")
        replay_frames = collect_replay_turn(
            rpc, session_id, turn_id, tool_results, completed_event_id, timeout=120
        )
        log(f"replay carries the persisted completed turn ({len(replay_frames)} frame(s))")
        verify_workspace(workspace, env, "after replay")
        log("workspace after replay: ok")
        assert_gateway_owner(serve, store, gateway_port, "before gateway 2 stop")
        rpc.close()
        rpc = None
        stop_process(serve, "gateway 2", serve_log)
        serve = None

        log("all checks passed")
        print("TEST PASSED", flush=True)
        return 0
    except HarnessError as error:
        print(f"TEST FAILED: {error}", flush=True)
        return 1
    except Exception:
        traceback.print_exc()
        print("TEST FAILED: unexpected harness error", flush=True)
        return 1
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        try:
            if rpc is not None:
                rpc.force_close()
        except Exception:
            pass
        try:
            if serve is not None:
                force_stop(serve)
        except Exception:
            pass
        if fixture is not None:
            try:
                fixture.stop()
            except Exception:
                pass


if __name__ == "__main__":
    sys.exit(main())
