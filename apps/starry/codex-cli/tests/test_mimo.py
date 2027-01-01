#!/usr/bin/env python3
"""Exercise the host relay on loopback without an account or a guest."""
import http.client
import http.server
import io
import json
from pathlib import Path
import re
import socket
import sys
import threading
import tomllib
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from live import exercise
from mimo import MODELS, Session, guest


class GuestTest(unittest.TestCase):
    def test_live_turn_requires_both_reply_and_notification_in_either_order(self):
        ready = (b'CODEX_LIVE_COMPILE_PASSED\r\nCODEX_LIVE_CHAT_READY 123456abcdef\r\n'
                 b'OpenAI Codex mimo-v2.6-pro\r\n')
        notice = b'\x1b]9;ReadyNow\x07'
        done = (b'FileSaved\x1b]9;FileSaved\x1b\\exit Codex\r\n'
                b'CODEX_LIVE_CHAT_PASSED\r\n')
        for first, complete in (
            (notice + b'ReadyNow', True), (b'ReadyNow' + notice, True),
            (notice, False), (b'ReadyNow', False), (b'ReadyNow\x1b]9;ReadyNow', False),
        ):
            with self.subTest(first=first):
                driver, peer = socket.socketpair()
                with driver, peer:
                    peer.sendall(ready + first + (done if complete else b''))
                    peer.shutdown(socket.SHUT_WR)
                    if complete:
                        exercise(driver.fileno(), io.BytesIO())
                    else:
                        with self.assertRaises(RuntimeError):
                            exercise(driver.fileno(), io.BytesIO())
                    driver.shutdown(socket.SHUT_WR)
                    with peer.makefile('rb') as sent:
                        self.assertEqual(b'answer.txt' in sent.read(), complete)

    def test_serial_failures_before_and_after_login(self):
        session = Session('fixture', MODELS[0], ['chat'])
        command, _ = guest(session, 'http://127.0.0.1', 'chat', 100, 30)
        config = Path(command[command.index('--qemu-config') + 1])
        patterns = tomllib.loads(config.read_text())['fail_regex']
        for line in (
            'ARCEOS_PANIC_EMERGENCY', 'panicked at src/main.rs:42:1', 'Kernel panic: init',
            "thread 'main' panicked at main.rs:10:2",
            '[  0.52 axcpu:48] Page fault at 0x1000', 'Unhandled #PF @ 0x1234',
            'Segmentation fault (core dumped)', 'codex: fatal error',
            'kill: No such process', 'sys_prctl: unsupported option 23', 'CODEX_MIMO_FAILED',
        ):
            with self.subTest(line=line):
                self.assertTrue(any(re.search(p, f'boot\r\n{line}\r\n') for p in patterns))

        chat = ('Welcome to Starry OS!\r\n› Explain panic and page fault in Codex.\r\n'
                '• A Rust error may contain "panicked at".\r\n'
                '› Describe segmentation fault and No such process.\r\n')
        # The serial matcher drops old bytes. Its window can start mid-prompt.
        for start in range(len(chat)):
            for pattern in patterns:
                self.assertNotRegex(chat[start:], pattern)


class RelayTest(unittest.TestCase):
    def setUp(self):
        self.session = None
        stub = patch('http.client.HTTPSConnection')
        self.upstream = stub.start()
        self.addCleanup(stub.stop)

    def start_relay(self, modes, **options):
        self.session = Session('fixture', MODELS[0], modes, **options)
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), self.session.handler())
        self.port = server.server_port
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
        thread.start()
        self.addCleanup(thread.join, 2)
        self.addCleanup(server.shutdown)

    def request(self, path='/exec/responses', body=None, method='POST'):
        if self.session is None:
            self.start_relay(['exec'], prompt=b"single ' quote\n$HOME")
        client = http.client.HTTPConnection('127.0.0.1', self.port, timeout=3)
        try:
            if body is None and method == 'POST':
                body = json.dumps({'model': MODELS[0]})
            client.request(method, self.session.base + path, body)
            response = client.getresponse()
            return response.status, response.read()
        finally:
            client.close()

    def test_local_routes_and_model_selection(self):
        self.assertEqual(self.request('/prompt', method='GET'), (200, self.session.prompt))
        self.assertEqual(self.request('/answer', b'42'), (200, b''))
        self.assertEqual(self.session.answer, b'42')
        self.assertEqual(self.request('/chat/responses')[0], 404)
        self.assertEqual(self.request(body=b'{"model":"other"}')[0], 400)
        self.upstream.assert_not_called()

    def test_sse_and_usage(self):
        data = (b'data: {"type":"response.output_item.done","item":{"type":"function_call"}}\n\n'
                b'event: response.completed\r\ndata: {"type":"response.completed",\r\n'
                b': keep-alive\r\ndata: "response":{"usage":{"total_tokens":9}}}\r\n\r\n')
        # A replay after the terminal event is still forwarded, but only a
        # new request can contribute another completion and its usage.
        for count, body in enumerate((data + data, data), 1):
            response = io.BytesIO(body)
            response.status = 200
            self.upstream.return_value.getresponse.return_value = response
            self.assertEqual(self.request(), (200, body))
            self.assertIsNone(self.session.error)
            self.assertEqual(self.session.stats, {
                'requests': count, 'completed': count, 'tokens': 9 * count,
                'tool_calls': {'exec': count},
            })

    def test_incomplete_stream(self):
        # The JSON is complete, but the SSE event lacks its terminating blank line.
        data = (b'data: {"type":"response.created"}\n\n'
                b'data: {"type":"response.completed","response":{"usage":{"total_tokens":9}}}\n')
        response = io.BytesIO(data)
        response.status = 200
        self.upstream.return_value.getresponse.return_value = response
        self.assertEqual(self.request(), (200, data))
        self.assertEqual(self.session.error, 'MiMo stream ended before response.completed')
        self.assertEqual(self.session.stats['completed'], 0)
        self.assertEqual(self.session.stats['tokens'], 0)

    def test_chat_rate_limit_recovery(self):
        def respond(status, event=None):
            data = b'data: ' + json.dumps({'type': event, 'response': {}}).encode() + b'\n\n'
            response = io.BytesIO(data)
            response.status = status
            self.upstream.return_value.getresponse.return_value = response
            self.assertEqual(self.request('/chat/responses')[0], status)

        self.start_relay(['chat'])
        respond(429)
        self.assertIn('429', self.session.error)
        respond(200, 'response.completed')
        self.assertIsNone(self.session.error)
        respond(429)
        self.assertIn('429', self.session.error)
        respond(200, 'response.created')
        self.assertIn('response.completed', self.session.error)

        respond(429)
        respond(200, 'response.completed')
        self.assertIn('response.completed', self.session.error)

        # The metered regression must account for every failed request.
        self.start_relay(['task', 'chat'], limit=24)
        respond(429)
        respond(200, 'response.completed')
        self.assertIn('429', self.session.error)

    def test_provider_errors(self):
        for status, expected in ((302, 502), (401, 502), (403, 502), (429, 429)):
            with self.subTest(status=status):
                response = io.BytesIO(b'private provider details')
                response.status = status
                self.upstream.return_value.getresponse.return_value = response
                code, data = self.request()
                self.assertEqual(code, expected)
                self.assertNotIn(b'private provider details', data)
                self.assertIn(str(status), self.session.error)
        self.upstream.return_value.getresponse.side_effect = TimeoutError()
        self.assertEqual(self.request()[0], 502)
        self.assertIn('TimeoutError', self.session.error)
        self.assertEqual(self.session.stats['completed'], 0)


if __name__ == '__main__':
    unittest.main()
