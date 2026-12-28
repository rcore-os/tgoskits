#!/usr/bin/env python3
"""Exercise the CI event reader with real sockets and controlled frame delivery."""

import importlib.util
import json
import socket
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch


PROBE_PATH = (
    Path(__file__).resolve().parents[2]
    / "test-suit/axvisor/qemu/aarch64/general/probes/pool.py"
)
SPEC = importlib.util.spec_from_file_location("pool_http_probe", PROBE_PATH)
probe = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(probe)

WEB_SPEC = importlib.util.spec_from_file_location(
    "dashboard_http_probe",
    Path(__file__).resolve().parents[2] / "test-suit/axvisor/qemu/common/web-ui/http_probe.py",
)
dashboard = importlib.util.module_from_spec(WEB_SPEC)
WEB_SPEC.loader.exec_module(dashboard)

CONTROL_SPEC = importlib.util.spec_from_file_location(
    "control_plane_http_probe",
    Path(__file__).resolve().parents[2]
    / "test-suit/axvisor/qemu/aarch64/http-control-plane/control-plane/http_probe.py",
)
control = importlib.util.module_from_spec(CONTROL_SPEC)
CONTROL_SPEC.loader.exec_module(control)


def text_frame(body):
    payload = json.dumps(body).encode("utf-8")
    return bytes([0x81, len(payload)]) + payload


class EventReaderTests(unittest.TestCase):
    def test_partial_frame_can_resume_after_a_short_read_deadline(self):
        expected = {"type": "status", "id": 7, "status": "running"}
        frame = text_frame(expected)
        for module, reader in (
            (probe, probe.read_json_frame),
            (dashboard, dashboard.receive_text),
        ):
            for split in (1, 2, len(frame) - 1):
                with self.subTest(module=module.__name__, split=split):
                    client, server = self.socket_pair()
                    websocket = module.WebSocket(client, frame[:split])
                    with self.assertRaises(TimeoutError):
                        reader(websocket, time.monotonic() + 0.01)
                    server.sendall(frame[split:] + frame)
                    for _ in range(2):
                        self.assertEqual(
                            reader(websocket, time.monotonic() + 0.1), expected
                        )

    def test_dashboard_consumes_buffered_snapshot_and_bounds_partial_frames(self):
        client, _server = self.socket_pair()
        snapshot = {"type": "snapshot", "vms": []}
        stream = dashboard.WebSocket(client, text_frame(snapshot) + b"\x81")
        self.assertEqual(dashboard.receive_text(stream, time.monotonic() + 0.05), snapshot)
        client.settimeout(10)
        started = time.monotonic()
        with self.assertRaises((AssertionError, TimeoutError)):
            dashboard.receive_text(stream, started + 0.05)
        self.assertLess(time.monotonic() - started, 1)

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
        with patch.object(probe.socket, "create_connection", return_value=client):
            websocket = probe.open_websocket("/ws/events")

        for expected in (snapshot, event):
            self.assertEqual(
                probe.read_json_frame(websocket, time.monotonic() + 0.05),
                expected,
            )

    def test_reads_frames_split_between_buffer_and_socket(self):
        expected = {"type": "removed", "id": 7}
        frame = text_frame(expected)
        for split in (0, 1, 2, len(frame) - 1):
            with self.subTest(split=split):
                client, server = self.socket_pair()
                server.sendall(frame[split:])
                websocket = probe.WebSocket(client, frame[:split])
                self.assertEqual(
                    probe.read_json_frame(websocket, time.monotonic() + 1),
                    expected,
                )

    def test_incomplete_frames_report_the_read_deadline(self):
        frame = text_frame({"type": "snapshot", "vms": []})
        for prefix in (b"", frame[:1], frame[:-1]):
            with self.subTest(prefix_length=len(prefix)):
                client, server = self.socket_pair()
                if prefix:
                    server.sendall(prefix)
                websocket = probe.WebSocket(client, b"")
                with self.assertRaisesRegex(TimeoutError, "WebSocket frame"):
                    probe.read_json_frame(websocket, time.monotonic() + 0.05)

    def test_subscribes_before_action_and_only_matching_events_advance_rest(self):
        advance = probe.EVENT_PROGRESS["advance"]
        for expected, method, path, event, final in (
            ("running", "POST", "/api/vms/7/resume",
             {"type": "status", "id": 7, "status": "running"},
             (200, {"status": "running"})),
            (None, "DELETE", "/api/vms/7",
             {"type": "removed", "id": 7}, (404, None)),
        ):
            with self.subTest(expected=expected):
                websocket = SimpleNamespace(buffered=b"frames", close=Mock())
                open_events = Mock(return_value=websocket)
                frames = [
                    {"type": "snapshot", "vms": [{"id": 7, "status": "paused"}]},
                    {"type": event["type"], "id": 8, "status": "running"},
                    {"type": "status", "id": 7, "status": "paused"},
                    event,
                ]
                subscribed = False
                reads = 0

                def read_frame(stream, deadline):
                    nonlocal subscribed
                    self.assertIs(stream, websocket)
                    frame = frames.pop(0)
                    if frame["type"] == "snapshot":
                        subscribed = True
                    return frame

                def request(verb, route):
                    nonlocal reads
                    self.assertTrue(subscribed, "action preceded subscription snapshot")
                    if verb != "GET":
                        return (204, None) if expected is None else (200, {"ok": True})
                    reads += 1
                    if reads == 1:
                        return 200, {"status": "paused"}
                    self.assertEqual(frames, [], "unrelated event triggered a REST read")
                    return final

                # Filtering is a protocol assertion, not a race against the
                # host scheduler's ability to deliver these synthetic frames.
                with patch.dict(advance.__globals__, {
                    "time": SimpleNamespace(monotonic=lambda: 0.0),
                }):
                    result = advance(
                        request, open_events, read_frame, method, path, budget=1
                    )
                self.assertEqual(result[0], 204 if expected is None else 200)
                self.assertEqual(reads, 2)
                open_events.assert_called_once_with()
                websocket.close.assert_called_once()

    def test_ready_rest_returns_without_waiting_for_an_event(self):
        for module, client, opener, reader_name in (
            (probe, probe.__dict__, "open_websocket", "read_json_frame"),
            (dashboard, dashboard.__dict__, "expect_upgrade", "receive_text"),
            (control, control.EVENT_CLIENT, "expect_upgrade", "receive_text"),
        ):
            with self.subTest(module=module.__name__):
                websocket = SimpleNamespace(buffered=b"unused", close=Mock())
                reader = Mock(return_value={"type": "snapshot", "vms": []})
                request = Mock(side_effect=[
                    (200, {"ok": True}), (200, {"status": "running"}),
                ])
                with (
                    patch.dict(client, {
                        opener: Mock(return_value=websocket), reader_name: reader,
                    }),
                    patch.object(module, "_request", request),
                    patch.object(
                        module.EVENT_PROGRESS["wait_state"].__globals__["time"],
                        "sleep", side_effect=AssertionError("unnecessary wait"),
                    ),
                ):
                    module.request("POST", "/api/vms/7/start")
                reader.assert_called_once()
                websocket.close.assert_called_once()

    def test_missing_or_stalled_notification_allows_authoritative_rest_resync(self):
        for prefix in (b"", b"\x81"):
            with self.subTest(prefix=prefix):
                client, _server = self.socket_pair()
                websocket = probe.WebSocket(client, prefix)
                request = Mock(side_effect=[
                    (200, {"status": "paused"}), (200, {"status": "running"}),
                ])
                wait_state = probe.EVENT_PROGRESS["wait_state"]
                with patch.dict(wait_state.__globals__, {"EVENT_RESYNC_INTERVAL": 0.01}):
                    body = wait_state(
                        request, 7, "running", time.monotonic() + 0.5,
                        websocket, probe.read_json_frame,
                    )
                self.assertEqual(body["status"], "running")

    def test_event_wait_prefers_matching_notification_to_resync(self):
        wait_state = probe.EVENT_PROGRESS["wait_state"]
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
                websocket = probe.WebSocket(client, text_frame(event))
                request = Mock(return_value=(200, {"status": "paused"}))
                with self.assertRaisesRegex(AssertionError, "last REST"):
                    probe.EVENT_PROGRESS["wait_state"](
                        request, 7, expected, time.monotonic() + 0.01,
                        websocket, probe.read_json_frame,
                    )

    def test_failed_action_and_invalid_snapshot_close_subscription(self):
        for snapshot, result in (
            ({"type": "snapshot", "vms": []}, (409, {"error": "conflict"})),
            ({"type": "status", "id": 7}, None),
        ):
            with self.subTest(snapshot=snapshot):
                websocket = SimpleNamespace(close=Mock())
                request = Mock(return_value=result)
                args = (
                    request, lambda: websocket, Mock(return_value=snapshot),
                    "POST", "/api/vms/7/start",
                )
                if result is None:
                    with self.assertRaisesRegex(AssertionError, "snapshot"):
                        probe.EVENT_PROGRESS["advance"](*args, budget=1)
                    request.assert_not_called()
                else:
                    self.assertEqual(probe.EVENT_PROGRESS["advance"](*args, budget=1), result)
                    request.assert_called_once()
                websocket.close.assert_called_once()


if __name__ == "__main__":
    unittest.main()
