#!/usr/bin/env python3
"""Exercise the host relay on loopback without an account, a guest, or the network."""
import http.client
import http.server
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import tomllib
import unittest

APP = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(APP))
from online import DEFAULT_MODEL, Session, guest, parse_upstream  # noqa: E402


class FakeUpstream:
    """Loopback stand-in for an Anthropic-compatible endpoint."""

    def __init__(self, status=200, content_type='text/event-stream', body=b'', responses=None):
        self.status = status
        self.content_type = content_type
        self.body = body
        self.responses = list(responses) if responses is not None else None
        self.seen = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                size = int(self.headers.get('Content-Length', 0))
                outer.seen.append({'path': self.path, 'headers': dict(self.headers),
                                   'body': json.loads(self.rfile.read(size))})
                if outer.responses is not None:
                    if len(outer.responses) > 1:
                        status, content_type, body = outer.responses.pop(0)
                    else:
                        status, content_type, body = outer.responses[0]
                else:
                    status, content_type, body = outer.status, outer.content_type, outer.body
                self.send_response(status)
                self.send_header('Content-Type', content_type)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, args=(.02,), daemon=True)
        self.thread.start()

    @property
    def url(self):
        return f'http://127.0.0.1:{self.server.server_port}/anthropic'

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(2)


def sse(*events):
    return b''.join(b'event: x\ndata: ' + json.dumps(e).encode() + b'\n\n' for e in events)


STREAM = sse(
    {'type': 'message_start', 'message': {'usage': {'input_tokens': 7}}},
    {'type': 'content_block_start', 'content_block': {'type': 'tool_use', 'name': 'Bash'}},
    {'type': 'message_delta', 'usage': {'output_tokens': 5}},
    {'type': 'message_stop'},
)


class RelayCase(unittest.TestCase):
    def start(self, **upstream_options):
        self.upstream = FakeUpstream(**upstream_options)
        self.addCleanup(self.upstream.close)
        parser = type('P', (), {'error': staticmethod(self.fail)})
        self.session = Session('secret-key', parse_upstream(parser, self.upstream.url),
                               'real-model', prompt=b"single ' quote\n$HOME")
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), self.session.handler())
        self.port = server.server_port
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
        thread.start()
        self.addCleanup(thread.join, 2)
        self.addCleanup(server.shutdown)

    def request(self, path, body=None, method='POST'):
        client = http.client.HTTPConnection('127.0.0.1', self.port, timeout=5)
        try:
            client.request(method, path, body)
            response = client.getresponse()
            return response.status, response.read()
        finally:
            client.close()

    def messages(self, payload=None, query=''):
        body = json.dumps(payload or {'model': 'guest-placeholder', 'stream': True})
        return self.request(f'{self.session.base}/v1/messages{query}', body)


class LocalRouteTest(RelayCase):
    def test_prompt_and_answer_routes(self):
        self.start()
        base = self.session.base
        self.assertEqual(self.request(base + '/prompt', method='GET'),
                         (200, self.session.prompt))
        self.assertEqual(self.request(base + '/answer', b'42'), (200, b''))
        self.assertEqual(self.session.answer, b'42')
        self.assertEqual(self.request(base + '/done', b'ok')[0], 404)
        self.assertEqual(self.upstream.seen, [])

    def test_wrong_token_and_bad_bodies_never_reach_upstream(self):
        self.start()
        self.assertEqual(self.request('/wrong/v1/messages', b'{}')[0], 404)
        self.assertEqual(self.request(self.session.base + '/v1/other', b'{}')[0], 404)
        self.assertEqual(self.request(self.session.base + '/v1/messages', b'not json')[0], 400)
        self.assertEqual(self.request(self.session.base + '/v1/messages', b'[1]')[0], 400)
        self.assertEqual(self.request(self.session.base + '/v1/messages', b'')[0], 413)
        self.assertEqual(self.upstream.seen, [])


class ForwardTest(RelayCase):
    def test_stream_forwarding_rewrites_model_and_injects_credentials(self):
        self.start(body=STREAM)
        status, data = self.messages(query='?beta=true')
        self.assertEqual((status, data), (200, STREAM))
        seen = self.upstream.seen[0]
        self.assertEqual(seen['path'], '/anthropic/v1/messages?beta=true')
        self.assertEqual(seen['body']['model'], 'real-model')
        self.assertEqual(seen['headers']['x-api-key'], 'secret-key')
        self.assertEqual(seen['headers']['Authorization'], 'Bearer secret-key')
        self.assertEqual(self.session.stats, {'requests': 1, 'completed': 1, 'tool_calls': 1,
                                              'input_tokens': 7, 'output_tokens': 5})
        self.assertIsNone(self.session.error)

    def test_json_response_is_counted(self):
        message = {'type': 'message', 'usage': {'input_tokens': 3, 'output_tokens': 4},
                   'content': [{'type': 'text'}, {'type': 'tool_use'}]}
        self.start(content_type='application/json', body=json.dumps(message).encode())
        self.assertEqual(self.messages()[0], 200)
        self.assertEqual(self.session.stats, {'requests': 1, 'completed': 1, 'tool_calls': 1,
                                              'input_tokens': 3, 'output_tokens': 4})

    def test_incomplete_stream_is_an_error(self):
        self.start(body=sse({'type': 'message_start', 'message': {}}))
        self.messages()
        self.assertEqual(self.session.error, 'Upstream stream ended before message_stop')
        self.assertEqual(self.session.stats['completed'], 0)

    def test_upstream_errors_are_relayed_with_a_hint(self):
        for status, hint in ((401, 'check the API key'), (404, 'check --upstream and --model'),
                             (429, 'rate limit or quota exceeded'), (500, 'request failed')):
            with self.subTest(status=status):
                self.start(status=status, content_type='application/json', body=b'{"e":1}')
                self.assertEqual(self.messages(), (status, b'{"e":1}'))
                self.assertEqual(self.session.error, f'Upstream HTTP {status}: {hint}')
                self.assertNotIn('secret-key', self.session.error)

    def test_malformed_json_response_returns_clean_bad_gateway(self):
        self.start(content_type='application/json', body=b'{not valid json')
        status, body = self.messages()
        self.assertEqual(status, 502)
        self.assertNotIn(b'HTTP/1.0 200', body)
        self.assertTrue(self.session.error.startswith('Upstream transport failed'))

    def test_transport_failure_is_a_bad_gateway(self):
        self.start()
        self.upstream.close()
        status, _ = self.messages()
        self.assertEqual(status, 502)
        self.assertTrue(self.session.error.startswith('Upstream transport failed'))

    def test_transient_upstream_error_recovers_after_retry(self):
        self.start(responses=[
            (429, 'application/json', b'{"e":1}'),
            (503, 'application/json', b'{"e":2}'),
            (200, 'text/event-stream', STREAM),
        ])
        self.assertEqual(self.messages(), (429, b'{"e":1}'))
        self.assertEqual(self.session.error, 'Upstream HTTP 429: rate limit or quota exceeded')
        self.assertEqual(self.messages(), (503, b'{"e":2}'))
        self.assertEqual(self.session.error, 'Upstream HTTP 503: request failed')
        self.assertEqual(self.messages(), (200, STREAM))
        self.assertIsNone(self.session.error)
        self.assertEqual(self.session.stats['completed'], 1)

    def test_non_recoverable_upstream_error_stays_sticky(self):
        self.start(responses=[
            (401, 'application/json', b'{"e":1}'),
            (200, 'text/event-stream', STREAM),
        ])
        self.assertEqual(self.messages(), (401, b'{"e":1}'))
        self.assertEqual(self.session.error, 'Upstream HTTP 401: check the API key')
        self.assertEqual(self.messages(), (200, STREAM))
        self.assertEqual(self.session.error, 'Upstream HTTP 401: check the API key')


class ConfigTest(unittest.TestCase):
    def test_upstream_validation(self):
        errors = []
        parser = type('P', (), {'error': staticmethod(errors.append)})
        for bad in ('ftp://x', 'https://', 'https://x/a?b=1', 'https://x/a#f', 'x'):
            parse_upstream(parser, bad)
        self.assertEqual(len(errors), 5)
        self.assertEqual(parse_upstream(parser, 'https://a.example/anthropic').hostname,
                         'a.example')

    def test_guest_environment_never_carries_the_credential(self):
        for var in ('CLAUDE_ONLINE_API_KEY', 'ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN', 'DEEPSEEK_API_KEY'):
            os.environ[var] = 'secret-key'
            self.addCleanup(os.environ.pop, var, None)
        session = Session('secret-key', None, DEFAULT_MODEL, prompt=b'x')
        _, env = guest(session, 'http://10.0.2.2:1/t')
        self.assertNotIn('secret-key', env.values())
        self.assertEqual(env['CLAUDE_ONLINE_BASE'], 'http://10.0.2.2:1/t')
        self.assertEqual(env['CLAUDE_ONLINE_MODEL'], DEFAULT_MODEL)

    def test_serial_failure_patterns(self):
        session = Session('k', None, DEFAULT_MODEL, prompt=b'x')
        command, _ = guest(session, 'http://10.0.2.2:1/t')
        config = Path(command[command.index('--qemu-config') + 1])
        patterns = tomllib.loads(config.read_text())['fail_regex']
        for line in ('ARCEOS_PANIC_EMERGENCY', 'panicked at src/main.rs:42:1',
                     'Kernel panic: init', "thread 'main' panicked at main.rs:10:2",
                     '[  0.52 axcpu:48] Page fault at 0x1000', 'Unhandled #PF @ 0x1234',
                     'Segmentation fault (core dumped)', 'claude: fatal error',
                     'kill: No such process', 'CLAUDE_ONLINE_FAILED'):
            with self.subTest(line=line):
                self.assertTrue(any(re.search(p, f'boot\r\n{line}\r\n') for p in patterns))
        transcript = ('Welcome to Starry OS!\r\n> Explain panic and page fault in Claude.\r\n'
                      '* A Rust error may contain "panicked at".\r\n'
                      '> Describe segmentation fault and No such process.\r\n')
        # The serial matcher drops old bytes. Its window can start mid-line.
        for start in range(len(transcript)):
            for pattern in patterns:
                self.assertNotRegex(transcript[start:], pattern)

    def test_guest_script_is_valid_posix_sh(self):
        subprocess.run(['sh', '-n', str(APP / 'online.sh')], check=True)


if __name__ == '__main__':
    unittest.main()
