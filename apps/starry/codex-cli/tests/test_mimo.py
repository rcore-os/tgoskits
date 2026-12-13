#!/usr/bin/env python3
"""Exercise the host relay on loopback without an account or a guest."""
import http.client
import http.server
import io
import json
from pathlib import Path
import sys
import threading
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from mimo import MODELS, Session


class RelayTest(unittest.TestCase):
    def setUp(self):
        self.session = Session('fixture', MODELS[0], ['exec'], prompt=b"single ' quote\n$HOME")
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), self.session.handler())
        self.port = server.server_port
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
        thread.start()
        self.addCleanup(thread.join, 2)
        self.addCleanup(server.shutdown)
        stub = patch('http.client.HTTPSConnection')
        self.upstream = stub.start()
        self.addCleanup(stub.stop)

    def request(self, path='/exec/responses', body=None, method='POST'):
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
                b'data: {"type":"response.completed","response":{"usage":{"total_tokens":9}}}\n\n')
        response = io.BytesIO(data)
        response.status = 200
        self.upstream.return_value.getresponse.return_value = response
        self.assertEqual(self.request(), (200, data))
        self.assertEqual(self.session.stats, {'requests': 1, 'completed': 1, 'tokens': 9,
                                              'tool_calls': {'exec': 1}})

    def test_incomplete_stream(self):
        response = io.BytesIO(b'data: {"type":"response.created"}\n\n')
        response.status = 200
        self.upstream.return_value.getresponse.return_value = response
        self.request()
        self.assertIn('response.completed', self.session.error)
        self.assertEqual(self.session.stats['completed'], 0)

    def test_provider_errors(self):
        for status in (302, 401, 403, 429):
            with self.subTest(status=status):
                response = io.BytesIO(b'private provider details')
                response.status = status
                self.upstream.return_value.getresponse.return_value = response
                code, data = self.request()
                self.assertEqual(code, 502)
                self.assertNotIn(b'private provider details', data)
                self.assertIn(str(status), self.session.error)
        self.upstream.return_value.getresponse.side_effect = TimeoutError()
        self.assertEqual(self.request()[0], 502)
        self.assertIn('TimeoutError', self.session.error)
        self.assertEqual(self.session.stats['completed'], 0)


if __name__ == '__main__':
    unittest.main()
