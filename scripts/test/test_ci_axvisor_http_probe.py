#!/usr/bin/env python3
"""Exercise the CI event reader with real sockets and controlled frame delivery."""

import importlib.util
import json
import socket
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch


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


def text_frame(body):
    payload = json.dumps(body).encode("utf-8")
    return bytes([0x81, len(payload)]) + payload


class ObservedDeadlineSocket(socket.socket):
    """Keep real socket I/O; record its budget before each receive."""

    def __init__(self, stream, clock):
        super().__init__(fileno=stream.detach())
        self.clock = clock
        self.read_budgets = []

    def recv(self, *args, **kwargs):
        self.read_budgets.append((self.clock[0], self.gettimeout()))
        try:
            chunk = super().recv(*args, **kwargs)
        except TimeoutError:
            # Model a scheduling gap after the real read has timed out.
            self.clock[0] += 2
            raise
        self.clock[0] += 0.02
        return chunk


class EventReaderTests(unittest.TestCase):
    def test_dashboard_consumes_buffered_frames_and_bounds_partial_frames(self):
        client, _server = self.socket_pair()
        snapshot = {"type": "snapshot", "vms": []}
        stream = dashboard.WebSocket(client, text_frame(snapshot) + b"\x81")
        self.assertEqual(dashboard.receive_text(stream, time.monotonic() + 0.05), snapshot)
        clock = [0.0]
        client = ObservedDeadlineSocket(client, clock)
        self.addCleanup(client.close)
        client.settimeout(10)
        stream.stream = client
        with patch.object(dashboard, "time", SimpleNamespace(monotonic=lambda: clock[0])):
            with self.assertRaises((AssertionError, TimeoutError)):
                dashboard.receive_text(stream, 0.05)
        self.assert_read_deadline(client, 0.05)

        greeting = b"browser console attached"
        prompt = b"~ #"
        for reader in ("console", "drain"):
            with self.subTest(reader=reader, delivery="upgrade-buffer"):
                client, server = self.socket_pair()
                server.sendall(
                    b"HTTP/1.1 101 Switching Protocols\r\n\r\n"
                    + bytes([0x82, len(greeting)]) + greeting
                    + bytes([0x82, len(prompt)]) + prompt
                )
                with patch.object(dashboard.socket, "create_connection", return_value=client):
                    websocket, response = dashboard.open_websocket("/ws/vm-7")
                self.assertTrue(response.startswith(b"HTTP/1.1 101"))
                dashboard.receive_until(websocket, greeting)
                self.assertTrue(websocket.buffered)
                self.assertEqual(self.read_console(reader, websocket), prompt)
                self.assertEqual(websocket.buffered, b"")

            with self.subTest(reader=reader, delivery="partial-frame"):
                client, server = self.socket_pair()
                clock = [0.0]
                client = ObservedDeadlineSocket(client, clock)
                self.addCleanup(client.close)
                client.settimeout(10)
                websocket = dashboard.WebSocket(client, b"\x82")
                # Complete the header and one payload byte. The missing byte
                # must use what remains of the same absolute frame deadline.
                server.sendall(b"\x02x")
                with patch.object(dashboard, "time", SimpleNamespace(monotonic=lambda: clock[0])):
                    with self.assertRaisesRegex(TimeoutError, "(?:WebSocket frame|timed out)"):
                        self.read_console(reader, websocket)
                self.assertGreater(len(client.read_budgets), 1)
                self.assert_read_deadline(client, 0.05)

    def read_console(self, reader, websocket):
        if reader == "console":
            return dashboard.receive_some(websocket, dashboard.time.monotonic() + 0.05)
        return dashboard.drain_available(websocket, 0.05)

    def assert_read_deadline(self, stream, deadline):
        self.assertTrue(stream.read_budgets)
        for received_at, timeout in stream.read_budgets:
            self.assertAlmostEqual(timeout, deadline - received_at)
        self.assertEqual(stream.gettimeout(), 10)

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


if __name__ == "__main__":
    unittest.main()
