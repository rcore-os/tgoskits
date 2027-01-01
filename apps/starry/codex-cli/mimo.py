#!/usr/bin/env python3
"""Run a single Codex task or an interactive session inside Starry QEMU."""
import argparse
from contextlib import contextmanager
import getpass
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import termios
import threading

MODELS = ('mimo-v2.6-pro', 'mimo-v2.6-flash', 'mimo-v2.6-pro-ultraspeed')


def read_key(parser):
    if sys.stdin.isatty():
        key = getpass.getpass('MiMo Token Plan key: ')
    else:
        key = sys.stdin.readline().strip()
    if not key.startswith('tp-') or not key[3:] or not key.isascii() or not key.isprintable():
        parser.error('expected a MiMo Token Plan key on stdin')
    return key


class Session:
    """Keep the real credential on the host and only forward Responses requests."""

    def __init__(self, key, model, modes, *, prompt=None, limit=None):
        self.key = key
        self.model = model
        self.token = secrets.token_hex(16)
        self.base = f'/{self.token}/v1'
        self.routes = {f'{self.base}/{mode}/responses': mode for mode in modes}
        self.prompt = prompt
        self.answer = None
        self.exited = False
        self.limit = limit
        self.lock = threading.Lock()
        self.stats = {'requests': 0, 'completed': 0, 'tokens': 0,
                      'tool_calls': dict.fromkeys(modes, 0)}
        self.error = None
        self.interactive = set(self.routes.values()) == {'chat'}
        self.limited_at = None

    def finish_request(self, request_id, error=None, *, rate_limited=False):
        with self.lock:
            if error is not None:
                if self.interactive and rate_limited:
                    if self.error and self.limited_at is None:
                        return  # Preserve an earlier non-recoverable failure.
                    # Already in-flight requests cannot prove recovery.
                    self.limited_at = self.stats['requests']
                else:
                    self.limited_at = None
                self.error = error
            elif self.limited_at is not None and request_id > self.limited_at:
                self.error = None
                self.limited_at = None

    def record(self, event, mode):
        if not isinstance(event, dict):
            raise ValueError('invalid response event')
        with self.lock:
            if event.get('type') == 'response.output_item.done':
                if event['item']['type'] in ('function_call', 'custom_tool_call'):
                    self.stats['tool_calls'][mode] += 1
            if event.get('type') == 'response.completed':
                usage = event['response'].get('usage') or {}
                self.stats['completed'] += 1
                self.stats['tokens'] += usage.get('total_tokens', 0)

    def handler(self):
        session = self

        class Handler(http.server.BaseHTTPRequestHandler):
            timeout = 15

            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path != session.base + '/prompt' or session.prompt is None:
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header('Content-Length', str(len(session.prompt)))
                self.end_headers()
                self.wfile.write(session.prompt)

            def do_POST(self):
                mode = session.routes.get(self.path)
                answer = session.prompt is not None and self.path == session.base + '/answer'
                done = self.path == session.base + '/done' and session.prompt is None
                if not (mode or answer or done):
                    self.send_error(404)
                    return
                try:
                    size = int(self.headers.get('Content-Length', 0))
                except ValueError:
                    self.send_error(400)
                    return
                if not 0 < size <= 2 * 1024 * 1024:
                    self.send_error(413)
                    return
                body = self.rfile.read(size)
                if len(body) != size:
                    self.send_error(400)
                    return
                if answer or done:
                    if done:
                        session.exited = body == b'ok'
                    else:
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
                if not isinstance(payload, dict) or payload.get('model') != session.model:
                    self.send_error(400)
                    return
                with session.lock:
                    if session.limit and session.stats['requests'] >= session.limit:
                        self.send_error(429)
                        return
                    session.stats['requests'] += 1
                    request_id = session.stats['requests']
                self.forward(body, mode, request_id)

            def forward(self, body, mode, request_id):
                upstream = http.client.HTTPSConnection('token-plan-cn.xiaomimimo.com', timeout=60)
                started = False
                try:
                    upstream.request('POST', '/v1/responses', body, {
                        'Content-Type': 'application/json', 'Authorization': 'Bearer ' + session.key,
                        'Accept': 'text/event-stream',
                        'User-Agent': 'codex-cli/0.115.0',
                    })
                    response = upstream.getresponse()
                    if response.status != 200:
                        hint = {401: 'check the Token Plan key', 403: 'access denied',
                                429: 'rate limit or quota exceeded'}.get(response.status, 'request failed')
                        error = f'MiMo HTTP {response.status}: {hint}'
                        session.finish_request(request_id, error, rate_limited=response.status == 429)
                        self.send_error(429 if response.status == 429 else 502, error)
                        return
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream')
                    self.end_headers()
                    started = True
                    completed = False
                    data = bytearray()
                    for line in response:
                        # Account only through the first complete response.completed
                        # event. Forward trailing bytes and still check for I/O errors.
                        if not completed and line.startswith(b'data:'):
                            data.extend(line[5:])  # Keep newlines between JSON fragments.
                        elif line in (b'\n', b'\r\n'):
                            if data.lstrip().startswith(b'{'):
                                event = json.loads(data)
                                session.record(event, mode)
                                if event.get('type') == 'response.completed':
                                    completed = True
                            data.clear()
                        self.wfile.write(line)
                    error = None if completed else 'MiMo stream ended before response.completed'
                    session.finish_request(request_id, error)
                except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError, AttributeError) as exc:
                    error = f'MiMo transport failed: {type(exc).__name__}'
                    session.finish_request(request_id, error)
                    if not started:
                        self.send_error(502, error)
                finally:
                    upstream.close()

        return Handler


APP = Path(__file__).resolve().parent
REPO = APP.parents[2]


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


def guest(session, base, mode, cols, rows):
    command = ['cargo', 'xtask', 'starry', 'app', 'qemu', '-t', 'codex-cli',
               '--arch', 'x86_64', '--qemu-config', str(APP / 'qemu-x86_64-mimo.toml')]
    env = dict(os.environ, CODEX_MIMO_MODEL=session.model, CODEX_MIMO_MODE=mode,
               CODEX_MIMO_ROWS=str(rows), CODEX_MIMO_COLS=str(cols), CODEX_MIMO_BASE=base)
    return command, env


def launch(session, mode):
    with relay(session, '10.0.2.2') as base:
        command, env = guest(session, base, mode, *shutil.get_terminal_size((100, 30)))
        if mode == 'chat':
            before = termios.tcgetattr(sys.stdin)
            try:
                return subprocess.run(command, env=env, cwd=REPO).returncode
            finally:
                termios.tcsetattr(sys.stdin, termios.TCSANOW, before)
        with tempfile.TemporaryFile() as log:
            result = subprocess.run(command, env=env, cwd=REPO, stdin=subprocess.DEVNULL,
                                    stdout=log, stderr=subprocess.STDOUT)
            if result.returncode and not session.error:
                log.seek(max(0, log.tell() - 2048))
                print(log.read().decode(errors='replace'), file=sys.stderr)
            return result.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--model', choices=MODELS, default=MODELS[0])
    sub = parser.add_subparsers(dest='mode', required=True)
    sub.add_parser('exec').add_argument('prompt')
    sub.add_parser('chat')
    args = parser.parse_args()
    prompt = None
    if args.mode == 'exec':
        if not args.prompt.strip():
            parser.error('expected a non-empty prompt')
        prompt = args.prompt.encode()
    elif not sys.stdin.isatty() or not sys.stdout.isatty():
        parser.error('chat requires an interactive terminal')
    session = Session(read_key(parser), args.model, [args.mode], prompt=prompt)
    print(f'Starting Starry with {args.model} ...', file=sys.stderr, flush=True)
    status = launch(session, args.mode)
    if session.error:
        raise SystemExit(session.error)
    if status:
        raise SystemExit(f'Starry session failed (status {status})')
    stats = session.stats
    print(f"MiMo responses: {stats['completed']}, tool calls: {stats['tool_calls'][args.mode]}",
          file=sys.stderr)
    if args.mode == 'chat' and not session.exited:
        raise SystemExit('Codex did not exit cleanly')
    if args.mode == 'exec':
        if not session.answer or not session.stats['completed']:
            raise SystemExit('Codex did not return a completed answer')
        print(session.answer.decode(errors='replace').rstrip('\n'))


if __name__ == '__main__':
    main()
