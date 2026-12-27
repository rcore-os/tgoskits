#!/usr/bin/env python3
"""Deterministic local Cursor CLI API for the non-interactive smoke test.

Cursor's CLI uses its private Connect/protobuf API rather than an
OpenAI-compatible endpoint.  The field numbers below are specific to Cursor CLI
2026.12.23-045d656 and were cross-checked against the wire observations in
xSAVIKx/agent-signals (Apache-2.0) and pi-cursor-reins' protocol notes.
Upgrading the pinned CLI requires rechecking this server.
"""
from __future__ import annotations

import base64
import gzip
import http.server
import json
import queue
import socketserver
import struct
import sys
import threading
import time
import uuid


def _varint(n: int) -> bytes:
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out += bytes([b | 0x80])
        else:
            return out + bytes([b])


def pb(*fields) -> bytes:
    out = b""
    for number, value in fields:
        if isinstance(value, int):
            out += _varint(number << 3) + _varint(value)
        else:
            if isinstance(value, str):
                value = value.encode()
            out += _varint(number << 3 | 2) + _varint(len(value)) + value
    return out


def _read_varint(data: bytes, index: int) -> tuple[int, int]:
    value = shift = 0
    while True:
        byte = data[index]
        index += 1
        value |= (byte & 0x7F) << shift
        shift += 7
        if byte < 0x80:
            return value, index


def pb_fields(data: bytes):
    index = 0
    while index < len(data):
        key, index = _read_varint(data, index)
        number, wire = key >> 3, key & 7
        if wire == 0:
            value, index = _read_varint(data, index)
        elif wire == 2:
            size, index = _read_varint(data, index)
            value = data[index:index + size]
            index += size
        elif wire == 1:
            value, index = data[index:index + 8], index + 8
        elif wire == 5:
            value, index = data[index:index + 4], index + 4
        else:
            raise ValueError(f"unsupported protobuf wire type {wire}")
        yield number, wire, value


def pb_get(data: bytes | None, *path: int) -> bytes | None:
    for number in path:
        if not isinstance(data, bytes):
            return None
        try:
            found = [value for field, wire, value in pb_fields(data)
                     if field == number and wire == 2]
        except (ValueError, IndexError):
            return None
        data = found[0] if found else None
    return data if isinstance(data, bytes) else None


def pb_int(data: bytes | None, number: int) -> int:
    if data is None:
        return 0
    try:
        for field, wire, value in pb_fields(data):
            if field == number and wire == 0:
                return int(value)
    except (ValueError, IndexError):
        pass
    return 0


MODEL = pb((1, "fixture"), (3, "fixture"), (4, "Fixture"), (5, "Fixture"))
REPLY = {
    "aiserver.v1.AiService/GetUsableModels": pb((1, MODEL)),
    "aiserver.v1.AiService/GetDefaultModelForCli": pb((1, MODEL)),
}
HEARTBEAT = pb((1, pb((13, b""))))
TURN_ENDED = pb((1, pb((14, b""))))
CHECKPOINT = pb((3, b""))


def _jwt() -> str:
    def b64(value: object) -> str:
        return base64.urlsafe_b64encode(
            json.dumps(value).encode()).rstrip(b"=").decode()

    now = int(time.time())
    return "%s.%s.c2ln" % (
        b64({"alg": "HS256", "typ": "JWT"}),
        b64({"sub": "cursor-cli-fixture", "iat": now, "exp": now + 86400}),
    )


def _envelope(payload: bytes, flags: int = 0) -> bytes:
    return bytes([flags]) + struct.pack(">I", len(payload)) + payload


def _unenvelope(data: bytes) -> list[tuple[int, bytes]]:
    out = []
    index = 0
    while index + 5 <= len(data):
        flags = data[index]
        size = struct.unpack(">I", data[index + 1:index + 5])[0]
        payload = data[index + 5:index + 5 + size]
        index += 5 + size
        if flags & 1:
            payload = gzip.decompress(payload)
        out.append((flags, payload))
    return out


def _text_message(text: str) -> bytes:
    return pb((1, pb((1, pb((1, text))))))


def _shell_message(command: str, workdir: str, action_id: int) -> bytes:
    call_id = f"cursor-fixture-{action_id}"
    # The client uses field 8 as the parsed command form when deciding whether
    # the action is well formed.  It is required before a shell call can run.
    parsed = pb((2, pb(
        (1, "sh"),
        (2, pb((1, "-c"), (2, command))),
        (3, command),
    )))
    shell = pb(
        (1, command),
        (2, workdir),
        (3, 30000),
        (4, call_id),
        (5, "shell"),
        (8, parsed),
    )
    return pb((2, pb((1, action_id), (15, call_id), (2, shell))))


def _shell_result(data: bytes) -> dict | None:
    """Decode AgentClientMessage.exec_client_message.shell_result."""
    outer = pb_get(data, 2, 2)
    if outer is None:
        return None
    success = pb_get(outer, 1)
    failure = pb_get(outer, 2)
    outcome = success if success is not None else failure
    if outcome is None:
        return None
    stdout = pb_get(outcome, 5) or b""
    stderr = pb_get(outcome, 6) or b""
    return {
        "command": (pb_get(outcome, 1) or b"").decode(errors="replace"),
        "working_directory": (pb_get(outcome, 2) or b"").decode(errors="replace"),
        "exit_code": pb_int(outcome, 3),
        "stdout": stdout.decode(errors="replace"),
        "stderr": stderr.decode(errors="replace"),
        "rejected": success is None,
    }


class TaskScenario:
    """Run one model turn that performs a small real file/shell task."""

    def __init__(self, token: str, workdir: str, prompt: str):
        self.token = token
        self.workdir = workdir
        self.prompt = prompt
        self.steps = [
            "\n".join([
                "set -eu",
                "cat > hello.sh <<'CURSOR_SH'",
                "#!/bin/sh",
                f"printf '%s\\n' 'TASK_OUTPUT_{token}'",
                "CURSOR_SH",
                "chmod +x hello.sh",
                f"printf '%s\\n' 'starry_old_{token}' > note.txt",
            ]),
            "\n".join([
                "set -eu",
                f"sed -i 's/starry_old_{token}/starry_new_{token}/' note.txt",
                "./hello.sh > result.txt",
                "grep -F 'TASK_OUTPUT_%s' result.txt" % token,
            ]),
            "\n".join([
                "set -eu",
                f"test \"$(cat note.txt)\" = 'starry_new_{token}'",
                "cat note.txt",
            ]),
        ]
        self.step = 0
        self.prompt_seen = False
        self.results: list[dict] = []
        self.errors: list[str] = []
        self.lock = threading.Lock()

    def accept_prompt(self, text: str) -> bool:
        with self.lock:
            if self.prompt_seen:
                self.errors.append("received a second user prompt")
                return False
            self.prompt_seen = True
            if text != self.prompt or self.token not in text:
                self.errors.append("unexpected prompt: %r" % text[:300])
            return True

    def next_action(self) -> bytes | None:
        with self.lock:
            if self.step >= len(self.steps):
                return None
            action_id = self.step + 1
            command = self.steps[self.step]
            self.step += 1
            return _shell_message(command, self.workdir, action_id)

    def record_result(self, data: bytes) -> None:
        result = _shell_result(data)
        with self.lock:
            if result is None:
                self.errors.append("missing shell result in client message")
                return
            self.results.append(result)
            if result["exit_code"] != 0:
                self.errors.append(
                    "shell action exited %s: %s" % (
                        result["exit_code"], result["stderr"][:300]))

    def summary(self, platform: str, exit_status: int, marker: bool) -> dict:
        return {
            "platform": platform,
            "exit_status": exit_status,
            "success_marker_seen": marker,
            "prompt_seen": self.prompt_seen,
            "actions_sent": self.step,
            "actions_with_result": len(self.results),
            "action_exit_codes": [item["exit_code"] for item in self.results],
            "errors": self.errors,
        }

    def success_text(self) -> str:
        return "TASK_DONE_" + self.token

    def failure_text(self) -> str:
        return "STARRY_CURSOR_CLI_TASK_FAILED"

    def passed(self, exit_status: int, marker: bool) -> bool:
        return (
            exit_status == 0
            and marker
            and self.prompt_seen
            and self.step >= len(self.steps)
            and len(self.results) == len(self.steps)
            and not self.errors
        )


class _Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request, client_address):
        # Cursor's HTTP client closes idle keep-alive connections with a reset.
        # socketserver treats that normal transport event as a server
        # traceback, even when the scenario completed cleanly.
        if isinstance(sys.exc_info()[1], (
                ConnectionResetError, BrokenPipeError, ConnectionAbortedError)):
            return
        super().handle_error(request, client_address)

    def server_bind(self):
        # Avoid a blocking DNS/FQDN lookup during startup.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


class _Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        return

    def _read_body(self) -> bytes:
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            out = b""
            while True:
                line = self.rfile.readline()
                if not line:
                    break
                size = int(line.split(b";", 1)[0].strip() or b"0", 16)
                if size == 0:
                    self.rfile.readline()
                    break
                out += self.rfile.read(size)
                self.rfile.readline()
        else:
            out = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.headers.get("Content-Encoding") == "gzip":
            out = gzip.decompress(out)
        return out

    def _send(self, status: int, content_type: str, payload: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_POST(self):
        rpc = self.path.split("?", 1)[0].lstrip("/")
        body = self._read_body()
        state: TaskScenario = self.server.scenario  # type: ignore[attr-defined]

        if rpc == "auth/exchange_user_api_key":
            self._send(200, "application/json", json.dumps(
                {"accessToken": _jwt(), "refreshToken": _jwt()}).encode())
        elif rpc == "aiserver.v1.BidiService/BidiAppend":
            # BidiAppend carries either hex in field 1 or binary in field 4.
            data = pb_get(body, 4)
            if data is None:
                try:
                    data = bytes.fromhex(
                        (pb_get(body, 1) or b"").decode())
                except ValueError:
                    data = b""
            run_id = (pb_get(body, 2, 1) or b"").decode(errors="replace")
            if run_id:
                self.server.queues.setdefault(run_id, queue.Queue()).put(data)  # type: ignore[attr-defined]
            self._send(200, "application/proto", b"")
        elif rpc == "agent.v1.AgentService/RunSSE":
            self._run_sse(state, body)
        elif rpc in REPLY:
            self._send(200, self.headers.get("Content-Type") or "application/proto",
                       REPLY[rpc])
        else:
            # Health, models/dashboard intents and telemetry are not part of the
            # assertions.  Successful empty protobuf/JSON responses keep the
            # CLI on its normal path without real network access.
            content_type = self.headers.get("Content-Type") or "application/proto"
            self._send(200, content_type,
                       b"{}" if "json" in content_type else b"")

    def do_GET(self):
        state = self.server.scenario  # type: ignore[attr-defined]
        path = self.path.split("?", 1)[0]
        if path == f"/fixture/{state.token}":
            state.net_hits = getattr(state, "net_hits", 0) + 1
            payload = f"NET_FIXTURE_{state.token}\n".encode()
            self._send(200, "text/plain", payload)
        else:
            self._send(404, "text/plain", b"not found\n")

    def _run_sse(self, state: TaskScenario, body: bytes):
        messages = _unenvelope(body)
        run_id = ((pb_get(messages[0][1], 1) if messages else None) or
                  b"").decode(errors="replace")
        self.send_response(200)
        self.send_header("Content-Type", "application/connect+proto")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

        def send(payload: bytes, flags: int = 0) -> None:
            envelope = _envelope(payload, flags)
            self.wfile.write(b"%x\r\n" % len(envelope) + envelope + b"\r\n")
            self.wfile.flush()

        q = self.server.queues.setdefault(run_id, queue.Queue())  # type: ignore[attr-defined]

        def take() -> bytes | None:
            try:
                return q.get(timeout=2)
            except queue.Empty:
                send(HEARTBEAT)
                return None

        try:
            prompt_done = False
            waiting_for_action = False
            while True:
                data = take()
                if data is None:
                    continue
                fields = [field for field, _wire, _value in pb_fields(data)]
                if not prompt_done:
                    if 1 not in fields:
                        continue
                    text_b = pb_get(data, 1, 2, 1, 1, 1)
                    text = (text_b or b"").decode(errors="replace")
                    if not state.accept_prompt(text):
                        send(_text_message(state.failure_text()))
                        send(CHECKPOINT)
                        send(TURN_ENDED)
                        break
                    prompt_done = True
                    action = state.next_action()
                    if action is not None:
                        send(action)
                        waiting_for_action = True
                    else:
                        send(_text_message(state.success_text()))
                        send(CHECKPOINT)
                        send(TURN_ENDED)
                        break
                elif waiting_for_action and (2 in fields or 4 in fields):
                    state.record_result(data)
                    waiting_for_action = False
                    action = state.next_action()
                    if action is not None:
                        send(action)
                        waiting_for_action = True
                    else:
                        send(_text_message(state.success_text()))
                        send(CHECKPOINT)
                        send(TURN_ENDED)
                        break
            send(b"{}", 2)
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        except OSError:
            pass
        self.close_connection = True


class MockServer:
    def __init__(self, scenario: TaskScenario):
        self.httpd = _Server(("127.0.0.1", 0), _Handler)
        self.httpd.scenario = scenario  # type: ignore[attr-defined]
        self.httpd.queues = {}  # type: ignore[attr-defined]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.port = self.httpd.server_port

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)
