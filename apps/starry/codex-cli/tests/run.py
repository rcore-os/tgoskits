#!/usr/bin/env python3
"""Exercise a real Codex CLI with a deterministic Responses API server."""
import argparse
import http.server
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import threading
import time
import uuid


def response_events(item, response_id):
    # Match the SSE fixtures in openai/codex rust-v0.115.0.
    events = [
        {'type': 'response.created', 'response': {'id': response_id}},
        {'type': 'response.output_item.done', 'item': item},
        {'type': 'response.completed', 'response': {'id': response_id}},
    ]
    return ''.join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n"
                   for event in events).encode()


def message(text):
    return {'type': 'message', 'role': 'assistant', 'id': text,
            'content': [{'type': 'output_text', 'text': text}]}


class Scenario:
    def __init__(self, token, output):
        self.token = token
        self.output = output
        self.step = 0
        self.resource_read = False
        self.error = None
        self.base_url = None
        self.lock = threading.Lock()

    def call(self, step):
        token = self.token
        commands = {
            0: 'set -e; cat input.txt; rg -n CODEX_INPUT input.txt',
            2: 'set -e; sh hello.sh; git diff --check; git diff -- input.txt',
            3: "set -e; git add input.txt hello.sh; git commit -m 'Codex noninteractive fixture'; git log -1 --format=%s",
            4: f"set -e; if command -v curl >/dev/null 2>&1; then curl -fsS {shlex.quote(self.base_url + '/resource')}; else wget -qO- {shlex.quote(self.base_url + '/resource')}; fi",
        }
        if step == 1:
            patch = (
                '*** Begin Patch\n*** Update File: input.txt\n@@\n'
                f'-CODEX_INPUT_{token}\n+CODEX_EDITED_{token}\n'
                '*** Add File: hello.sh\n+#!/bin/sh\n'
                f"+printf 'CODEX_RUN_{token}\\n'\n*** End Patch\n"
            )
            return {'type': 'custom_tool_call', 'name': 'apply_patch',
                    'input': patch, 'call_id': f'call-{step}'}
        return {'type': 'function_call', 'name': 'exec_command',
                'call_id': f'call-{step}', 'arguments': json.dumps({
                    'cmd': commands[step], 'shell': '/bin/sh', 'login': False,
                    'tty': False, 'yield_time_ms': 10000,
                    'max_output_tokens': 1500})}

    def respond(self, request):
        with self.lock:
            with (self.output / 'requests.jsonl').open('a') as trace:
                trace.write(json.dumps(request) + '\n')
            item = self.next_item(request)
            if item['type'] in ('function_call', 'custom_tool_call'):
                advertised = {tool.get('name') for tool in request.get('tools', [])}
                if item['name'] not in advertised:
                    raise ValueError(f"tool {item['name']} not advertised: {advertised}")
            self.step += 1
            response_id = f'resp-{self.step}'
            return response_id, item.get('call_id'), response_events(item, response_id)

    def trace_response(self, event, response_id, call_id, error=None):
        record = {'event': event, 'response_id': response_id, 'call_id': call_id,
                  'time': time.time()}
        with self.lock:
            if error is not None:
                self.error = error
                record['error'] = error
            with (self.output / 'responses.jsonl').open('a') as trace:
                trace.write(json.dumps(record) + '\n')

    def next_item(self, request):
        if self.step:
            previous = self.step - 1
            outputs = [item for item in request.get('input', [])
                       if item.get('call_id') == f'call-{previous}'
                       and item.get('type') in ('function_call_output', 'custom_tool_call_output')]
            if len(outputs) != 1:
                raise ValueError(f'missing result for call-{previous}')
            value = outputs[0]['output']
            text = value if isinstance(value, str) else json.dumps(value)
            expected = {
                0: [f'CODEX_INPUT_{self.token}', f'1:CODEX_INPUT_{self.token}'],
                1: ['hello.sh', 'input.txt'],
                2: [f'CODEX_RUN_{self.token}', f'+CODEX_EDITED_{self.token}'],
                3: ['Codex noninteractive fixture'],
                4: [f'CODEX_NETWORK_{self.token}'],
            }[previous]
            if not all(marker in text for marker in expected):
                raise ValueError(f'call-{previous} result mismatch: {text}')
            if previous != 1 and not re.search(
                    r'Process exited with code 0\b|"exit_code"\s*:\s*0\b', text):
                raise ValueError(f'call-{previous} did not exit successfully: {text}')
            if previous == 4 and not self.resource_read:
                raise ValueError('HTTP resource was not fetched')
        if self.step < 5:
            return self.call(self.step)
        if self.step == 5:
            return message('Fixture completed.')
        raise ValueError('unexpected extra model request')


class InteractiveScenario(Scenario):
    def next_item(self, request):
        items = request.get('input', [])
        if self.step == 0:
            if not any(item.get('role') == 'user' and
                       'Codex fixture first turn' in json.dumps(item.get('content')) for item in items):
                raise ValueError('first terminal prompt not received')
            return message('FixtureReplyOne')
        if self.step == 1:
            if not any(item.get('role') == 'user' and
                       'Codex fixture second turn' in json.dumps(item.get('content')) for item in items):
                raise ValueError('second terminal prompt not received')
            if not any(item.get('role') == 'assistant' and
                       'FixtureReplyOne' in json.dumps(item.get('content')) for item in items):
                raise ValueError('first reply missing from second turn context')
            command = f"printf 'TUI_COMMAND_{self.token}\\n' | tee tui-command.txt"
            return {'type': 'function_call', 'name': 'exec_command', 'call_id': 'tui-command',
                    'arguments': json.dumps({'cmd': command, 'shell': '/bin/sh', 'login': False,
                                             'yield_time_ms': 10000})}
        if self.step == 2:
            for item in items:
                if (item.get('type') == 'function_call_output' and
                    item.get('call_id') == 'tui-command' and
                    f'TUI_COMMAND_{self.token}' in json.dumps(item.get('output'))):
                    return message('FixtureReplyTwo')
            raise ValueError('terminal command result not received')
        raise ValueError('unexpected extra model request')


def handler_for(scenario, prefix):
    class Handler(http.server.BaseHTTPRequestHandler):
        timeout = 15

        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path != prefix + '/v1/resource':
                self.send_error(404)
                return
            with scenario.lock:
                scenario.resource_read = True
            self.send_response(200)
            self.end_headers()
            self.wfile.write(f'CODEX_NETWORK_{scenario.token}\n'.encode())

        def do_POST(self):
            if self.path != prefix + '/v1/responses':
                self.send_error(404)
                return
            try:
                size = int(self.headers['Content-Length'])
                if not 0 < size <= 4 * 1024 * 1024:
                    raise ValueError('invalid request size')
                request = self.rfile.read(size)
                if len(request) != size:
                    raise ValueError('incomplete request body')
                response_id, call_id, body = scenario.respond(json.loads(request))
            except OSError as error:
                scenario.trace_response('request_io_error', None, None, str(error))
                return
            except (KeyError, TypeError, ValueError) as error:
                scenario.trace_response('request_rejected', None, None, str(error))
                self.send_error(400)
                return
            scenario.trace_response('send_started', response_id, call_id)
            try:
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except OSError as error:
                scenario.trace_response('send_io_error', response_id, call_id, str(error))
                return
            # Use Codex events to tell which socket writes the client processed.
            scenario.trace_response('send_finished', response_id, call_id)
    return Handler


def stop_process(process):
    if process.poll() is not None:
        return
    try:
        os.killpg(process.pid, signal.SIGTERM)
        process.wait(timeout=10)
    except ProcessLookupError:
        pass
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--platform', choices=('linux', 'starry'), required=True)
    parser.add_argument('--tui', action='store_true', help='run the interactive terminal scenario')
    parser.add_argument('--codex', default='codex')
    parser.add_argument('--output-dir', type=Path, required=True)
    args = parser.parse_args()
    output = args.output_dir.resolve() / uuid.uuid4().hex
    output.mkdir(parents=True)
    token = uuid.uuid4().hex
    scenario = (InteractiveScenario if args.tui else Scenario)(token, output)
    prefix = '/' + token
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler_for(scenario, prefix))
    host = '127.0.0.1' if args.platform == 'linux' else '10.0.2.2'
    scenario.base_url = f'http://{host}:{server.server_port}{prefix}/v1'
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    app = Path(__file__).resolve().parents[1]
    repo = app.parents[2]
    env = os.environ.copy()
    env.update({'CODEX_TEST_API_URL': scenario.base_url, 'CODEX_TEST_TOKEN': token,
                'CODEX_BIN': str(Path(args.codex).resolve()) if '/' in args.codex else args.codex,
                'CODEX_TEST_WORK_DIR': str(output / 'fixture')})
    if args.tui:
        env['CODEX_TEST_TUI'] = '1'
    if args.platform == 'linux':
        env['CODEX_TEST_BIN_DIR'] = str(Path(env['CODEX_BIN']).parent)
        command = ['sh', str(app / 'tests/noninteractive.sh')]
        if args.tui:
            driver = output / 'codex-tui-drive'
            subprocess.run(['cc', '-Wall', '-Wextra', '-Werror', str(app / 'tests/tui.c'),
                            '-lutil', '-o', str(driver)], check=True)
            env['CODEX_TEST_TUI_DRIVER'] = str(driver)
            command.append('tui')
    else:
        qemu_config = 'qemu-x86_64-tui.toml' if args.tui else 'qemu-x86_64-noninteractive.toml'
        command = ['cargo', 'xtask', 'starry', 'app', 'qemu', '-t', 'codex-cli',
                   '--arch', 'x86_64', '--qemu-config',
                   str(app / qemu_config)]
    print(f'OUTPUT_DIR={output}', flush=True)
    try:
        with (output / 'run.log').open('w') as log:
            process = subprocess.Popen(command, env=env, cwd=repo, stdout=log,
                                       stderr=subprocess.STDOUT, start_new_session=True)
            try:
                exit_status = process.wait(timeout=1200)
            except subprocess.TimeoutExpired:
                stop_process(process)
                scenario.error = scenario.error or 'test command timed out after 1200s'
                exit_status = 124
            except BaseException:
                stop_process(process)
                raise
        completed = scenario.step == 3 if args.tui else scenario.step == 6 and scenario.resource_read
        error = scenario.error
        if error is None and exit_status:
            log_text = (output / 'run.log').read_text(errors='replace')
            runner_error = re.search(r'^Error: (QEMU timed out after \d+s)$', log_text, re.M)
            error = runner_error[1] if runner_error else f'test command exited with status {exit_status}'
        if error is None and not completed:
            error = 'incomplete mock scenario'
        passed = error is None
        report = {'platform': args.platform, 'suite': 'tui' if args.tui else 'noninteractive',
                  'exit_status': exit_status, 'model_requests': scenario.step,
                  'error': error, 'passed': passed}
        if not args.tui:
            report['resource_fetched'] = scenario.resource_read
        (output / 'result.json').write_text(json.dumps(report, indent=2) + '\n')
        print(json.dumps(report), flush=True)
        if not passed:
            print((output / 'run.log').read_text(errors='replace')[-16000:])
            raise SystemExit(1)
        suite = 'TUI' if args.tui else 'NONINTERACTIVE'
        print(f'CODEX_{suite}_SUITE_PASSED platform={args.platform}')
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


if __name__ == '__main__':
    main()
