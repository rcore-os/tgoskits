#!/usr/bin/env python3
"""Run one Claude Code task inside Starry QEMU through a host-side relay.

The real credential never leaves the host. The guest talks to a loopback relay
(reachable as 10.0.2.2 from QEMU user networking) that forwards Anthropic
Messages requests to a configurable Anthropic-compatible endpoint.
"""
import argparse
from contextlib import contextmanager
import getpass
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import threading
import urllib.parse

DEFAULT_UPSTREAM = 'https://api.deepseek.com/anthropic'
DEFAULT_MODEL = 'deepseek-flash'
MAX_BODY = 16 * 1024 * 1024
KEY_ENV = 'CLAUDE_ONLINE_API_KEY'


def read_key(parser):
    key = os.environ.get(KEY_ENV, '').strip()
    if not key:
        if sys.stdin.isatty():
            key = getpass.getpass('Anthropic-compatible API key: ')
        else:
            key = sys.stdin.readline().strip()
    if not key or not key.isascii() or not key.isprintable() or ' ' in key:
        parser.error(f'expected an API key on stdin or in ${KEY_ENV}')
    return key


def parse_upstream(parser, value):
    parts = urllib.parse.urlsplit(value)
    if parts.scheme not in ('http', 'https') or not parts.hostname or parts.query or parts.fragment:
        parser.error('--upstream must be an http(s) base URL without query or fragment')
    return parts


class Session:
    """Keep the real credential on the host and only forward Messages requests."""

    def __init__(self, key, upstream, model, *, prompt):
        self.key = key
        self.upstream = upstream
        self.model = model
        self.token = secrets.token_hex(16)
        self.base = f'/{self.token}'
        self.prompt = prompt
        self.answer = None
        self.lock = threading.Lock()
        self.stats = {'requests': 0, 'completed': 0, 'tool_calls': 0,
                      'input_tokens': 0, 'output_tokens': 0}
        self.error = None
        self._error_recoverable = False

    def finish_request(self, error=None, *, recoverable=False):
        with self.lock:
            if error is None:
                if self._error_recoverable:
                    self.error = None
                    self._error_recoverable = False
            elif self.error is None or self._error_recoverable:
                self.error = error
                self._error_recoverable = recoverable

    def record(self, event):
        """Update counters from one decoded Messages stream event or JSON message."""
        if not isinstance(event, dict):
            raise ValueError('invalid response event')
        kind = event.get('type')
        with self.lock:
            if kind == 'message_start':
                usage = (event.get('message') or {}).get('usage') or {}
                self.stats['input_tokens'] += usage.get('input_tokens', 0)
            elif kind == 'content_block_start':
                if (event.get('content_block') or {}).get('type') == 'tool_use':
                    self.stats['tool_calls'] += 1
            elif kind == 'message_delta':
                usage = event.get('usage') or {}
                self.stats['output_tokens'] += usage.get('output_tokens', 0)
            elif kind == 'message_stop':
                self.stats['completed'] += 1
            elif kind == 'message':
                usage = event.get('usage') or {}
                self.stats['input_tokens'] += usage.get('input_tokens', 0)
                self.stats['output_tokens'] += usage.get('output_tokens', 0)
                self.stats['tool_calls'] += sum(
                    1 for block in event.get('content') or []
                    if isinstance(block, dict) and block.get('type') == 'tool_use')
                self.stats['completed'] += 1

    def handler(self):
        session = self

        class Handler(http.server.BaseHTTPRequestHandler):
            timeout = 30

            def log_message(self, *_):
                pass

            def route(self):
                return urllib.parse.urlsplit(self.path)

            def do_GET(self):
                if self.route().path != session.base + '/prompt':
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header('Content-Length', str(len(session.prompt)))
                self.end_headers()
                self.wfile.write(session.prompt)

            def do_POST(self):
                target = self.route()
                answer = target.path == session.base + '/answer'
                messages = target.path == session.base + '/v1/messages'
                if not (answer or messages):
                    self.send_error(404)
                    return
                try:
                    size = int(self.headers.get('Content-Length', 0))
                except ValueError:
                    self.send_error(400)
                    return
                if not 0 < size <= MAX_BODY:
                    self.send_error(413)
                    return
                body = self.rfile.read(size)
                if len(body) != size:
                    self.send_error(400)
                    return
                if answer:
                    with session.lock:
                        session.answer = body
                    self.send_response(200)
                    self.send_header('Content-Length', '0')
                    self.end_headers()
                    return
                try:
                    payload = json.loads(body)
                except ValueError:
                    self.send_error(400)
                    return
                if not isinstance(payload, dict):
                    self.send_error(400)
                    return
                # The guest only knows a placeholder model; the host owns the real one.
                payload['model'] = session.model
                with session.lock:
                    session.stats['requests'] += 1
                self.forward(json.dumps(payload).encode(), target.query)

            def forward(self, body, query):
                up = session.upstream
                conn_type = (http.client.HTTPSConnection if up.scheme == 'https'
                             else http.client.HTTPConnection)
                upstream = conn_type(up.hostname, up.port, timeout=120)
                started = False
                headers = {
                    'Content-Type': 'application/json',
                    'x-api-key': session.key,
                    'Authorization': 'Bearer ' + session.key,
                    'anthropic-version': self.headers.get('anthropic-version', '2023-06-01'),
                    'Accept': self.headers.get('Accept', 'application/json'),
                    'User-Agent': 'claude-cli/starry-relay',
                }
                if self.headers.get('anthropic-beta'):
                    headers['anthropic-beta'] = self.headers['anthropic-beta']
                url = up.path.rstrip('/') + '/v1/messages' + ('?' + query if query else '')
                try:
                    upstream.request('POST', url, body, headers)
                    response = upstream.getresponse()
                    if response.status != 200:
                        hint = {401: 'check the API key', 403: 'access denied',
                                404: 'check --upstream and --model',
                                429: 'rate limit or quota exceeded'}.get(response.status, 'request failed')
                        recoverable = response.status == 429 or 500 <= response.status < 600
                        session.finish_request(
                            f'Upstream HTTP {response.status}: {hint}',
                            recoverable=recoverable,
                        )
                        data = response.read(MAX_BODY)
                        self.send_response(response.status)
                        self.send_header('Content-Type',
                                         response.getheader('Content-Type', 'application/json'))
                        self.send_header('Content-Length', str(len(data)))
                        self.end_headers()
                        started = True
                        self.wfile.write(data)
                        return
                    content_type = response.getheader('Content-Type', '')
                    if 'text/event-stream' not in content_type:
                        data = response.read(MAX_BODY)
                        session.record(json.loads(data))
                        self.send_response(200)
                        self.send_header('Content-Type', content_type or 'application/json')
                        self.send_header('Content-Length', str(len(data)))
                        self.end_headers()
                        started = True
                        self.wfile.write(data)
                        session.finish_request()
                        return
                    self.send_response(200)
                    self.send_header('Content-Type', content_type)
                    self.end_headers()
                    started = True
                    completed = False
                    for line in response:
                        if line.startswith(b'data:') and line[5:].lstrip().startswith(b'{'):
                            event = json.loads(line[5:])
                            session.record(event)
                            if event.get('type') == 'message_stop':
                                completed = True
                        self.wfile.write(line)
                        self.wfile.flush()
                    session.finish_request(
                        None if completed else 'Upstream stream ended before message_stop')
                except (OSError, http.client.HTTPException, ValueError, KeyError,
                        TypeError, AttributeError) as exc:
                    error = f'Upstream transport failed: {type(exc).__name__}'
                    session.finish_request(error)
                    if not started:
                        self.send_error(502, error)
                finally:
                    upstream.close()

        return Handler


APP = Path(__file__).resolve().parent
REPO = APP.parents[2]
QEMU_CONFIG = APP / 'qemu-x86_64-online.toml'


@contextmanager
def relay(session, host):
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), session.handler()) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://{host}:{server.server_port}{session.base}'
        finally:
            server.shutdown()
            thread.join()


def guest(session, base):
    command = ['cargo', 'xtask', 'starry', 'app', 'qemu', '-t', 'claude-code',
               '--arch', 'x86_64', '--qemu-config', str(QEMU_CONFIG)]
    env = dict(os.environ, CLAUDE_ONLINE_MODEL=session.model, CLAUDE_ONLINE_BASE=base)
    # The relay owns authentication; never let ambient credentials reach the build.
    for key in (KEY_ENV, 'ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN', 'DEEPSEEK_API_KEY'):
        env.pop(key, None)
    return command, env


def launch(session):
    with relay(session, '10.0.2.2') as base:
        command, env = guest(session, base)
        with tempfile.TemporaryFile() as log:
            result = subprocess.run(command, env=env, cwd=REPO, stdin=subprocess.DEVNULL,
                                    stdout=log, stderr=subprocess.STDOUT)
            if result.returncode and not session.error:
                log.seek(max(0, log.tell() - 2048))
                print(log.read().decode(errors='replace'), file=sys.stderr)
            return result.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--upstream', default=DEFAULT_UPSTREAM,
                        help='Anthropic-compatible base URL (default: %(default)s)')
    parser.add_argument('--model', default=DEFAULT_MODEL,
                        help='upstream model name (default: %(default)s)')
    sub = parser.add_subparsers(dest='mode', required=True)
    sub.add_parser('exec', help='run one non-interactive task').add_argument('prompt')
    args = parser.parse_args()
    upstream = parse_upstream(parser, args.upstream)
    if not args.model or not all(c.isalnum() or c in '._:/-' for c in args.model):
        parser.error('--model contains unsupported characters')
    if not args.prompt.strip():
        parser.error('expected a non-empty prompt')
    session = Session(read_key(parser), upstream, args.model, prompt=args.prompt.encode())
    print(f'Starting Starry with {args.model} via {upstream.netloc} ...',
          file=sys.stderr, flush=True)
    status = launch(session)
    if session.error:
        raise SystemExit(session.error)
    if status:
        raise SystemExit(f'Starry session failed (status {status})')
    stats = session.stats
    print(f"Responses: {stats['completed']}, tool calls: {stats['tool_calls']}, "
          f"tokens in/out: {stats['input_tokens']}/{stats['output_tokens']}",
          file=sys.stderr)
    if not session.answer or not stats['completed']:
        raise SystemExit('Claude Code did not return a completed answer')
    print(session.answer.decode(errors='replace').rstrip('\n'))


if __name__ == '__main__':
    main()
