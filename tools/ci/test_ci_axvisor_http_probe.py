#!/usr/bin/env python3
"""Exercise the CI event reader with real sockets and controlled frame delivery."""

import json
import socket
import struct
import sys
import time
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from threading import Thread
from types import SimpleNamespace
from unittest.mock import Mock, patch


sys.path.insert(0, str(
    Path(__file__).resolve().parents[2] / "tests/system/axvisor/qemu/common"
))
import event_progress as progress
import websocket_client as websocket
from http_client import HttpClient


def text_frame(body):
    payload = json.dumps(body).encode("utf-8")
    if len(payload) < 126:
        header = bytes([0x81, len(payload)])
    elif len(payload) <= 0xFFFF:
        header = b"\x81\x7e" + struct.pack("!H", len(payload))
    else:
        header = b"\x81\x7f" + struct.pack("!Q", len(payload))
    return header + payload


class EventReaderTests(unittest.TestCase):
    def test_partial_frame_resumes_without_losing_the_next_frame(self):
        for size in (0, 126, 65536):
            expected = {"type": "status", "id": 7, "padding": "x" * size}
            frame = text_frame(expected)
            for split in (1, 2, 3, len(frame) - 1):
                with self.subTest(size=size, split=split):
                    client, server = self.socket_pair()
                    stream = websocket.WebSocket(client, frame[:split])
                    with self.assertRaises(TimeoutError):
                        websocket.receive_text(stream, time.monotonic() + 0.01)
                    # Preload the suffix: large frames must not deadlock a
                    # blocking socketpair write before the reader starts.
                    if size <= 126:
                        server.sendall(frame[split:] + frame)
                    else:
                        stream.buffered += frame[split:] + frame
                    for _ in range(2):
                        self.assertEqual(
                            websocket.receive_text(stream, time.monotonic() + 1), expected
                        )

    def socket_pair(self):
        client, server = socket.socketpair()
        self.addCleanup(client.close)
        self.addCleanup(server.close)
        client.settimeout(0.5)
        return client, server

    def test_reads_handshake_snapshot_and_next_buffered_event(self):
        client, server = self.socket_pair()
        snapshot = {"type": "snapshot", "vms": []}
        event = {"type": "created", "id": 7}
        server.sendall(
            b"HTTP/1.1 101 Switching Protocols\r\n"
            b"Upgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
            + text_frame(snapshot)
            + text_frame(event)
        )
        with patch.object(websocket.socket, "create_connection", return_value=client):
            stream = websocket.expect_upgrade("http://127.0.0.1:8080", "/ws/events", 101, 0.5)
        self.addCleanup(stream.close)

        for expected in (snapshot, event):
            self.assertEqual(
                websocket.receive_text(stream, time.monotonic() + 0.05),
                expected,
            )

    def test_incomplete_frames_report_the_read_deadline(self):
        frame = text_frame({"type": "snapshot", "vms": []})
        for prefix in (b"", frame[:1], frame[:-1]):
            with self.subTest(prefix_length=len(prefix)):
                client, server = self.socket_pair()
                if prefix:
                    server.sendall(prefix)
                stream = websocket.WebSocket(client, b"")
                client.settimeout(10)
                started = time.monotonic()
                with self.assertRaisesRegex(TimeoutError, "WebSocket frame"):
                    websocket.receive_text(stream, started + 0.05)
                self.assertLess(time.monotonic() - started, 1)

    def test_upgrade_preserves_origin_and_non_switching_statuses(self):
        for status in (403, 404, 409):
            with self.subTest(status=status):
                client, server = self.socket_pair()
                server.sendall(("HTTP/1.1 %d Refused\r\nContent-Length: 0\r\n\r\n" % status).encode())
                with patch.object(websocket.socket, "create_connection", return_value=client):
                    stream = websocket.expect_upgrade(
                        "http://127.0.0.1:8080", "/ws/axvisor", status, 0.5,
                        origin="https://unrelated.example",
                    )
                self.addCleanup(stream.close)
                request = server.recv(4096)
                self.assertIn(b"GET /ws/axvisor HTTP/1.1\r\n", request)
                self.assertIn(b"Origin: https://unrelated.example\r\n", request)
                self.assertIn(b"Host: 127.0.0.1:8080\r\n", request)
                stream.close()

    def test_failed_upgrade_closes_its_socket(self):
        for response in (b"", b"HTTP/1.1 403 Refused\r\n\r\n"):
            with self.subTest(response=response):
                client, server = self.socket_pair()
                server.sendall(response)
                server.shutdown(socket.SHUT_WR)
                with patch.object(websocket.socket, "create_connection", return_value=client):
                    with self.assertRaises(AssertionError):
                        websocket.expect_upgrade("http://127.0.0.1:8080", "/ws/events", 101, 0.5)
                self.assertEqual(client.fileno(), -1)

    def test_subscribes_before_action_and_only_matching_events_advance_rest(self):
        for expected, method, path, event, final in (
            ("running", "POST", "/api/vms/7/resume",
             {"type": "status", "id": 7, "status": "running"},
             (200, {"status": "running"})),
            (None, "DELETE", "/api/vms/7",
             {"type": "removed", "id": 7}, (404, None)),
        ):
            with self.subTest(expected=expected):
                stream = SimpleNamespace(buffered=b"frames", close=Mock())
                open_events = Mock(return_value=stream)
                frames = [
                    {"type": "snapshot", "vms": [{"id": 7, "status": "paused"}]},
                    {"type": event["type"], "id": 8, "status": "running"},
                    {"type": "status", "id": 7, "status": "paused"},
                    event,
                ]
                subscribed = False
                reads = []

                def read_frame(connection, deadline):
                    nonlocal subscribed
                    self.assertIs(connection, stream)
                    frame = frames.pop(0)
                    if frame["type"] == "snapshot":
                        subscribed = True
                    return frame

                def request(verb, route):
                    self.assertTrue(subscribed, "action preceded subscription snapshot")
                    if verb != "GET":
                        return (204, None) if expected is None else (200, {"ok": True})
                    reads.append(route)
                    if len(reads) == 1:
                        return 200, {"status": "paused"}
                    self.assertEqual(frames, [], "unrelated event triggered a REST read")
                    return final

                # Filtering is a protocol assertion, not a race against the
                # host scheduler's ability to deliver these synthetic frames.
                with patch.dict(progress.__dict__, {
                    "time": SimpleNamespace(monotonic=lambda: 0.0),
                }):
                    with progress.actions(request, open_events, read_frame, 1) as act:
                        result = act(method, path)
                self.assertEqual(result[0], 204 if expected is None else 200)
                self.assertEqual(reads, ["/api/vms/7", "/api/vms/7"])
                open_events.assert_called_once_with()
                stream.close.assert_called_once()

    def test_ready_rest_returns_detail_without_waiting_or_reissuing_the_action(self):
        stream = SimpleNamespace(buffered=b"unused", close=Mock())
        reader = Mock(return_value={"type": "snapshot", "vms": []})
        detail = {"status": "running", "guest_entry_count": 3}
        now = 0.0

        def respond(method, path):
            nonlocal now
            if method == "POST":
                # A completion-awaited route may consume more than the event
                # budget. Its later authoritative check gets its own budget.
                now = 5.0
                return 200, {"ok": True}
            return 200, detail

        request = Mock(side_effect=respond)
        with patch.object(progress, "time", SimpleNamespace(
            monotonic=lambda: now,
            sleep=Mock(side_effect=AssertionError("unnecessary wait")),
        )):
            with progress.actions(request, lambda: stream, reader, 1) as act:
                result = act("POST", "/api/vms/7/start", with_detail=True)
        self.assertEqual(result, (200, {"ok": True}, detail))
        self.assertEqual(request.call_args_list, [
            unittest.mock.call("POST", "/api/vms/7/start"),
            unittest.mock.call("GET", "/api/vms/7"),
        ])
        reader.assert_called_once()
        stream.close.assert_called_once()

    def test_missing_or_stalled_notification_allows_authoritative_rest_resync(self):
        for prefix in (b"", b"\x81"):
            with self.subTest(prefix=prefix):
                client, _server = self.socket_pair()
                stream = websocket.WebSocket(client, prefix)
                request = Mock(side_effect=[
                    (200, {"status": "paused"}), (200, {"status": "running"}),
                ])
                wait_state = progress.wait_state
                with patch.dict(wait_state.__globals__, {"EVENT_RESYNC_INTERVAL": 0.01}):
                    body = wait_state(
                        request, 7, "running", time.monotonic() + 0.5,
                        stream, websocket.receive_text,
                    )
                self.assertEqual(body["status"], "running")

    def test_event_wait_prefers_matching_notification_to_resync(self):
        wait_state = progress.wait_state
        for matching_event in (True, False):
            with self.subTest(matching_event=matching_event):
                now = 0.0
                frames = [{"type": "status", "id": 8, "status": "running"}]
                if matching_event:
                    frames.append({"type": "status", "id": 7, "status": "running"})
                reads = 0

                def read_frame(websocket, deadline):
                    nonlocal now
                    self.assertEqual(deadline, 1.0)
                    if frames:
                        now += 0.25
                        return frames.pop(0)
                    now = deadline
                    raise TimeoutError("notification dropped")

                def request(method, path):
                    nonlocal reads
                    reads += 1
                    if reads == 1:
                        return 200, {"status": "paused"}
                    self.assertEqual(now, 0.5 if matching_event else 1.0)
                    self.assertEqual(frames, [])
                    return 200, {"status": "running"}

                with patch.dict(wait_state.__globals__, {
                    "time": SimpleNamespace(monotonic=lambda: now),
                }):
                    body = wait_state(
                        request, 7, "running", 2.0, object(), read_frame,
                    )
                self.assertEqual(body["status"], "running")
                self.assertEqual(reads, 2)

    def test_matching_notification_cannot_override_authoritative_rest(self):
        for expected, event in (
            ("running", {"type": "status", "id": 7, "status": "running"}),
            (None, {"type": "removed", "id": 7}),
        ):
            with self.subTest(expected=expected):
                client, _server = self.socket_pair()
                stream = websocket.WebSocket(client, text_frame(event))
                request = Mock(return_value=(200, {"status": "paused"}))
                with self.assertRaisesRegex(AssertionError, "last REST"):
                    progress.wait_state(
                        request, 7, expected, time.monotonic() + 0.01,
                        stream, websocket.receive_text,
                    )

    def test_failed_action_and_invalid_snapshot_close_subscription(self):
        for snapshot, result in (
            ({"type": "snapshot", "vms": []}, (409, {"error": "conflict"})),
            ({"type": "snapshot", "vms": []}, RuntimeError("lost response")),
            ({"type": "status", "id": 7}, None),
        ):
            with self.subTest(snapshot=snapshot):
                stream = SimpleNamespace(close=Mock())
                request = Mock(side_effect=result) if isinstance(result, Exception) else Mock(return_value=result)
                if result is None:
                    with self.assertRaisesRegex(AssertionError, "snapshot"):
                        with progress.actions(
                            request, lambda: stream, Mock(return_value=snapshot), 1
                        ) as act:
                            act("POST", "/api/vms/7/start")
                    request.assert_not_called()
                elif isinstance(result, Exception):
                    with self.assertRaisesRegex(RuntimeError, "lost response"):
                        with progress.actions(
                            request, lambda: stream, Mock(return_value=snapshot), 1
                        ) as act:
                            act("POST", "/api/vms/7/start")
                    request.assert_called_once()
                else:
                    with progress.actions(
                        request, lambda: stream, Mock(return_value=snapshot), 1
                    ) as act:
                        self.assertEqual(act("POST", "/api/vms/7/start"), result)
                    request.assert_called_once()
                stream.close.assert_called_once()

    def test_adjacent_actions_share_one_channel_and_a_late_frame_cannot_fake_completion(self):
        stream = SimpleNamespace(buffered=b"frames", close=Mock())
        open_events = Mock(return_value=stream)
        seen = []
        frames = [
            {"type": "snapshot", "vms": []},
            # Left queued by the first action; it matches the second one's target.
            {"type": "status", "id": 7, "status": "running"},
        ]
        state = {"now": 0.0, "status": "running"}

        def read_frame(connection, deadline):
            self.assertIs(connection, stream)
            if frames:
                frame = frames.pop(0)
                seen.append(frame["type"])
                return frame
            state["now"] = deadline
            raise TimeoutError("notification dropped")

        def request(verb, path):
            if verb != "GET":
                return 200, {"ok": True}
            return 200, {"status": state["status"]}

        with patch.object(progress, "time", SimpleNamespace(monotonic=lambda: state["now"])):
            with progress.actions(request, open_events, read_frame, 1) as act:
                self.assertEqual(act("POST", "/api/vms/7/start"), (200, {"ok": True}))
                # The authoritative state no longer satisfies the next action.
                state["status"] = "paused"
                with self.assertRaisesRegex(AssertionError, "never reached"):
                    act("POST", "/api/vms/7/resume")
        # One channel and one snapshot; the late frame only advanced a REST read.
        self.assertEqual(seen, ["snapshot", "status"])
        stream.close.assert_called_once()


class HttpTransportTests(unittest.TestCase):
    def test_real_requests_keep_raw_ranges_json_errors_and_empty_responses(self):
        calls = []

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.reply()

            def do_POST(self):
                self.reply()

            def do_DELETE(self):
                self.reply()

            def reply(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                calls.append((self.command, self.path, self.headers, body))
                status, content_type, payload = {
                    "/bytes": (206, "application/octet-stream", b"\x00\xff"),
                    "/json": (200, "application/json", b'{"ok": true}'),
                    "/extractor": (400, "text/plain", b"missing body"),
                    "/missing": (404, "application/json", b'{"error": "absent"}'),
                    "/empty": (204, "application/json", b""),
                }[self.path]
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Upload-Offset", "2")
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)

        def cleanup():
            server.shutdown()
            server.server_close()
            worker.join(timeout=2)
            self.assertFalse(worker.is_alive(), "HTTP fixture did not terminate")

        self.addCleanup(cleanup)
        worker.start()
        client = HttpClient("http://127.0.0.1:%d" % server.server_port, 1)
        status, headers, payload = client.raw("GET", "/bytes", {"Range": "bytes=0-1"})
        self.assertEqual((status, payload), (206, b"\x00\xff"))
        self.assertEqual(headers.get("Upload-Offset"), "2")
        self.assertEqual(client.json("POST", "/json", '{"input": 7}'), (200, {"ok": True}))
        self.assertEqual(client.request_status("POST", "/extractor", 1, 0.01), 400)
        self.assertEqual(client.json("GET", "/missing"), (404, {"error": "absent"}))
        self.assertEqual(client.json("DELETE", "/empty"), (204, None))
        self.assertEqual(calls[0][2].get("Range"), "bytes=0-1")
        self.assertEqual(calls[1][2].get("Content-Type"), "application/json")
        self.assertEqual(calls[1][3], b'{"input": 7}')


if __name__ == "__main__":
    unittest.main()
