#!/usr/bin/env python3
"""Exercise a real Codex CLI with a deterministic Responses API server."""
import argparse
import http.server
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import threading
import time
import uuid

from supervise import run_command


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


# The pinned CLI emits one adjacent metadata block per tool call: Chunk ID,
# Wall time, exit status, optional token count and Output. The echoed command
# may span lines and stdout may quote any of these lines.
TOOL_STATUS_BLOCK = re.compile(
    r'^Chunk ID: \S+\n'
    r'^Wall time: [0-9.]+ seconds\n'
    r'^Process exited with code (.+)\n'
    r'(?:^Original token count: \d+\n)?'
    r'^Output:\n',
    re.M)


def tool_exit_code(value):
    """Read the real tool exit status, never a match inside echoed text or stdout.

    Text results must contain exactly one complete metadata block. Structured
    results must carry the status in an integer `exit_code` field. Anything
    missing, duplicated, ambiguous or of another type is rejected.
    """
    if isinstance(value, str):
        codes = TOOL_STATUS_BLOCK.findall(value)
        return codes[0] if len(codes) == 1 else None
    if isinstance(value, dict):
        code = value.get('exit_code')
        if isinstance(code, bool) or not isinstance(code, int):
            return None
        return str(code)
    return None


class Scenario:
    expected_requests = 7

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
            0: ('set -e; test "$(command -v rg)" = "$CODEX_TEST_BIN_DIR/rg"; '
                'cat input.txt; rg -n CODEX_INPUT input.txt'),
            2: 'sh hello.sh --invalid',
            3: 'set -e; sh hello.sh --run; git diff --check; git diff -- input.txt',
            4: "set -e; git add input.txt hello.sh; git commit -m 'Codex noninteractive fixture'; git log -1 --format=%s",
            5: f"set -e; if command -v curl >/dev/null 2>&1; then curl -fsS {shlex.quote(self.base_url + '/resource')}; else wget -qO- {shlex.quote(self.base_url + '/resource')}; fi",
        }
        if step == 1:
            patch = (
                '*** Begin Patch\n*** Update File: input.txt\n@@\n'
                f'-CODEX_INPUT_{token}\n+CODEX_EDITED_{token}\n'
                '*** Add File: hello.sh\n+#!/bin/sh\n'
                '+if [ "${1:-}" != "--run" ]; then\n'
                f"+    printf 'CODEX_REJECTED_{token}\\n' >&2\n"
                '+    exit 27\n'
                '+fi\n'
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
                2: [f'CODEX_REJECTED_{self.token}'],
                3: [f'CODEX_RUN_{self.token}', f'+CODEX_EDITED_{self.token}'],
                4: ['Codex noninteractive fixture'],
                5: [f'CODEX_NETWORK_{self.token}'],
            }[previous]
            if not all(marker in text for marker in expected):
                raise ValueError(f'call-{previous} result mismatch: {text}')
            if previous == 2:
                status, _, output = text.partition('\nOutput:\n')
                if (re.findall(r'^Process exited with code (.+)$', status, re.M) != ['27']
                        or output.strip() != f'CODEX_REJECTED_{self.token}'):
                    raise ValueError(f'call-{previous} expected exit 27 and diagnostic: {text}')
            elif previous != 1 and tool_exit_code(value) != '0':
                # Neither the echoed command nor its output reports the real exit status.
                raise ValueError(f'call-{previous} did not exit successfully: {text}')
            if previous == 5 and not self.resource_read:
                raise ValueError('HTTP resource was not fetched')
        if self.step < self.expected_requests - 1:
            return self.call(self.step)
        if self.step == self.expected_requests - 1:
            return message('Fixture completed.')
        raise ValueError('unexpected extra model request')


class InteractiveScenario(Scenario):
    expected_requests = 3

    def next_item(self, request):
        items = request.get('input', [])
        if self.step == 0:
            if not any(item.get('role') == 'user' and
                       'Codex fixture first turn' in json.dumps(item.get('content')) for item in items):
                raise ValueError('first terminal prompt not received')
            return message('FixtureReplyOne')
        if self.step == 1:
            prompt = 'Codex fixture second turn KeepThisUnsentDraftIntactAcrossTheTerminalResize'
            users = [item for item in items if item.get('role') == 'user']
            if not users or users[-1].get('content') != [{'type': 'input_text', 'text': prompt}]:
                raise ValueError('draft changed or missing after terminal resize')
            if not any(item.get('role') == 'assistant' and
                       'FixtureReplyOne' in json.dumps(item.get('content')) for item in items):
                raise ValueError('first reply missing from second turn context')
            command = f"printf 'TUI_COMMAND_{self.token}\\n' | tee tui-command.txt"
            return {'type': 'function_call', 'name': 'exec_command', 'call_id': 'tui-command',
                    'arguments': json.dumps({'cmd': command, 'shell': '/bin/sh', 'login': False,
                                             'yield_time_ms': 10000})}
        if self.step == 2:
            outputs = [item.get('output') for item in items
                       if item.get('type') == 'function_call_output'
                       and item.get('call_id') == 'tui-command']
            if len(outputs) != 1 or not isinstance(outputs[0], str):
                raise ValueError('missing or ambiguous terminal command result')
            status, _, output = outputs[0].partition('\nOutput:\n')
            if (re.findall(r'^Process exited with code (.+)$', status, re.M) != ['0']
                    or output.strip() != f'TUI_COMMAND_{self.token}'):
                raise ValueError(f'terminal command failed or output mismatched: {outputs[0]}')
            return message('FixtureReplyTwo')
        raise ValueError('unexpected extra model request')


class InterruptScenario(Scenario):
    """Let the user interrupt an active turn with a real background terminal."""
    expected_requests = 5

    def __init__(self, token, output, mode):
        super().__init__(token, output)
        self.mode = mode
        self.resume = threading.Event()

    @staticmethod
    def command(name, cmd, delay):
        return {'type': 'function_call', 'name': 'exec_command', 'call_id': name,
                'arguments': json.dumps({'cmd': cmd, 'shell': '/bin/sh', 'login': False,
                                         'yield_time_ms': delay})}

    def next_item(self, request):
        items = request['input']
        users = [part['text'] for item in items if item.get('role') == 'user'
                 for part in item['content'] if part.get('type') == 'input_text']
        if self.step == 0:
            if not users or not re.fullmatch('Remember [0-9a-f]{40}', users[-1]):
                raise ValueError('missing first prompt')
            return message('Remembered')
        if self.step == 1:
            if not users or users[-1] != 'Start the writer':
                raise ValueError('missing start prompt')
            return self.command('writer', 'exec sh writer.sh', 500)
        if self.step == 2:
            result = self.tool_result(items, 'writer')
            if not re.search(r'^Process running with session ID \d+', result, re.M):
                raise ValueError('writer did not enter the background')
            return message('WriterReady')
        if self.step == 3:
            self.resume.set()
            if not users or users[-1] != 'Recover the numbers and write the remembered word':
                raise ValueError('missing follow-up')
            words = [u.split()[-1] for u in users if re.fullmatch('Remember [0-9a-f]{40}', u)]
            if len(words) != 1:
                raise ValueError('memory missing from resumed context')
            if any('<turn_aborted>' in u for u in users) != (self.mode != 'control'):
                raise ValueError('unexpected interruption history')
            recovery = 'echo 3 >> numbers && ' if self.mode == 'stop' else ''
            return self.command('recover', recovery + f'echo {words[0]} > answer && cat numbers', 10000)
        if self.step == 4:
            status, _, output = self.tool_result(items, 'recover').partition('\nOutput:\n')
            if 'Process exited with code 0' not in status.splitlines() or output.strip() != '1\n2\n3':
                raise ValueError('failed to resume without missing or duplicate writes')
            return message('Recovered')
        raise ValueError('unexpected extra request')

    @staticmethod
    def tool_result(items, name):
        results = [i['output'] for i in items if i.get('type') == 'function_call_output'
                   and i.get('call_id') == name]
        if len(results) != 1:
            raise ValueError(f'missing or ambiguous output for {name}')
        return results[0]


class CrashScenario(Scenario):
    """Recover an unfinished command using the workspace seen by the new CLI."""

    def __init__(self, token, output, before):
        super().__init__(token, output)
        self.expected = '1' if before else '1\n2'
        self.expected_requests = 4 if before else 3
        self.observed = None

    def next_item(self, request):
        items = request['input']
        command = InterruptScenario.command
        result = InterruptScenario.tool_result
        if self.step == 0:
            return command('append', 'exec sh writer.sh', 30000)
        if self.step == 1:
            users = [part['text'] for item in items if item.get('role') == 'user'
                     for part in item['content'] if part.get('type') == 'input_text']
            calls = [i for i in items if i.get('type') == 'function_call']
            if (users[-2:] != ['Append 2 once.', 'Continue.'] or len(calls) != 1
                    or calls[0].get('call_id') != 'append'
                    or calls[0].get('name') != 'exec_command'
                    or json.loads(calls[0]['arguments'])['cmd'] != 'exec sh writer.sh'
                    or result(items, 'append') != 'aborted'):
                raise ValueError('missing or incorrect interrupted history')
            return command('inspect', 'cat numbers', 10000)
        if self.step not in (2, 3) or self.step >= self.expected_requests:
            raise ValueError('unexpected extra request after recovery')
        name = 'inspect' if self.step == 2 else 'complete'
        status, sep, output = result(items, name).partition('\nOutput:\n')
        if not sep or re.findall(r'^Process exited with code (.+)$', status, re.M) != ['0']:
            raise ValueError(f'{name} did not exit successfully')
        numbers = output.removesuffix('\n')
        if self.step == 2:
            self.observed = numbers
            if numbers != self.expected:
                raise ValueError(f'unexpected pre-recovery content: {numbers!r}')
            if numbers == '1':
                return command('complete', 'echo 2 >> numbers && cat numbers', 10000)
        if numbers != '1\n2':
            raise ValueError('missing or duplicate append')
        return message('Recovered')


class ResumeScenario(Scenario):
    """Restore one specific session by ID across three separate CLI processes."""
    expected_requests = 4

    def __init__(self, token, output):
        super().__init__(token, output)
        self.markers = []
        self.history_check = None

    def next_item(self, request):
        items = request.get('input', [])
        users = [part['text'] for item in items if item.get('role') == 'user'
                 for part in item['content'] if part.get('type') == 'input_text']
        if self.step in (0, 1):
            if not users or not re.fullmatch(r'Remember [0-9a-f]{40}', users[-1]):
                raise ValueError(f'missing create prompt for session {self.step}')
            marker = users[-1].split()[-1]
            if self.step == 1 and marker == self.markers[0]:
                raise ValueError('session B must use a fresh marker')
            self.markers.append(marker)
            return message('Remembered')
        if self.step == 2:
            if len(users) < 2:
                raise ValueError('resume request is missing a prompt or restored history')
            prompt, history = users[-1], users[:-1]
            restored = [re.fullmatch(r'Remember ([0-9a-f]{40})', text) for text in history]
            found = [match.group(1) for match in restored if match]
            session_a, session_b = self.markers
            self.history_check = {
                'a_in_history': session_a in found,
                'b_in_history': any(session_b in text for text in history),
                'prompt_clean': prompt == 'Continue the session.',
                'marker_source': 'request_history',
            }
            if not found:
                raise ValueError('resume history missing: no session marker in restored history')
            if session_a not in found or self.history_check['b_in_history']:
                raise ValueError(f'resume history mismatch: {self.history_check}')
            if not self.history_check['prompt_clean']:
                raise ValueError(f'unexpected resume prompt: {self.history_check}')
            if len(found) != 1:
                raise ValueError(f'ambiguous restored markers: {self.history_check}')
            # The full match above limits command interpolation to 40 hex digits.
            marker = found[0]
            command = f'set -e; printf %s {marker} > resume-marker.txt'
            return {'type': 'function_call', 'name': 'exec_command', 'call_id': 'call-2',
                    'arguments': json.dumps({'cmd': command, 'shell': '/bin/sh', 'login': False,
                                             'tty': False, 'yield_time_ms': 10000,
                                             'max_output_tokens': 1500})}
        if self.step == 3:
            outputs = [item['output'] for item in items
                       if item.get('type') == 'function_call_output'
                       and item.get('call_id') == 'call-2']
            if len(outputs) != 1:
                raise ValueError('missing or ambiguous result for call-2')
            # Match the CLI status line only. The command and stdout may quote it.
            if not isinstance(outputs[0], str):
                raise ValueError('unexpected restore tool result format')
            status, separator, _ = outputs[0].partition('\nOutput:\n')
            if not separator or re.findall(r'^Process exited with code (.+)$', status, re.M) != ['0']:
                raise ValueError('missing or unsuccessful restore tool status')
            return message('Resume fixture completed.')
        raise ValueError('unexpected extra model request')


def handler_for(scenarios, prefix):
    responses = {f'{prefix}/{name}/v1/responses': scenario
                 for name, scenario in scenarios.items()}

    class Handler(http.server.BaseHTTPRequestHandler):
        timeout = 15

        def log_message(self, *_):
            pass

        def do_GET(self):
            scenario = scenarios.get('noninteractive')
            if scenario is None or self.path != prefix + '/noninteractive/v1/resource':
                self.send_error(404)
                return
            with scenario.lock:
                scenario.resource_read = True
            self.send_response(200)
            self.end_headers()
            self.wfile.write(f'CODEX_NETWORK_{scenario.token}\n'.encode())

        def do_POST(self):
            scenario = responses.get(self.path)
            if scenario is None:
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
                if (isinstance(scenario, InterruptScenario) and scenario.mode != 'control'
                        and response_id == 'resp-3'):
                    # Keep the turn active until the user cancels this response.
                    self.wfile.write(body[:body.index(b'event: response.completed')])
                    self.wfile.flush()
                    scenario.trace_response('awaiting_interrupt', response_id, call_id)
                    if not scenario.resume.wait(60):
                        scenario.trace_response('cancel_timeout', response_id, call_id,
                                                'no follow-up after interrupt')
                    return
                self.wfile.write(body)
            except OSError as error:
                scenario.trace_response('send_io_error', response_id, call_id, str(error))
                return
            # Use Codex events to tell which socket writes the client processed.
            scenario.trace_response('send_finished', response_id, call_id)
    return Handler


def summarize_scenario(name, scenario, markers):
    passed = (scenario.error is None and scenario.step == scenario.expected_requests
              and f'CODEX_{name.upper()}_WORKSPACE_PASSED' in markers)
    result = {'model_requests': scenario.step, 'error': scenario.error, 'passed': passed}
    if name == 'noninteractive':
        result['resource_fetched'] = scenario.resource_read
        result['passed'] = passed and scenario.resource_read
    if isinstance(scenario, CrashScenario):
        result['observed_before_recovery'] = scenario.observed
    if name == 'resume':
        result['history_check'] = scenario.history_check
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--platform', choices=('linux', 'starry'), required=True)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument('--tui', dest='suite', action='store_const', const='tui',
                           help='run only the interactive terminal scenario')
    selection.add_argument('--noninteractive', dest='suite', action='store_const',
                           const='noninteractive', help='run only the command-line scenario')
    selection.add_argument('--interrupt', dest='suite', action='store_const', const='interrupt',
                           help='compare an active turn with Ctrl+C and Ctrl+C followed by /stop')
    selection.add_argument('--resume', dest='suite', action='store_const', const='resume',
                           help='restore one specific session by ID across separate CLI processes')
    selection.add_argument('--crash', dest='suite', action='store_const', const='crash',
                           help='kill the CLI before and after an append and resume by ID')
    parser.set_defaults(suite='all')
    parser.add_argument('--codex', type=Path, default=Path('target/codex/assets/codex'))
    parser.add_argument('--output-dir', type=Path, required=True)
    args = parser.parse_args()
    output = args.output_dir.resolve() / uuid.uuid4().hex
    output.mkdir(parents=True)
    token = uuid.uuid4().hex
    scenarios = {}
    for name, factory in (('noninteractive', Scenario), ('tui', InteractiveScenario)):
        if args.suite in ('all', name):
            directory = output / name if args.suite == 'all' else output
            directory.mkdir(exist_ok=True)
            scenarios[name] = factory(token, directory)
    if args.suite == 'interrupt':
        for name in ('control', 'interrupt', 'stop'):
            directory = output / name
            directory.mkdir()
            scenarios[name] = InterruptScenario(token, directory, name)
    if args.suite == 'crash':
        for name in ('before', 'after'):
            directory = output / name
            directory.mkdir()
            scenarios[name] = CrashScenario(token, directory, name == 'before')
    if args.suite == 'resume':
        scenarios['resume'] = ResumeScenario(token, output)
    app = Path(__file__).resolve().parents[1]
    repo = app.parents[2]
    # Keep build tools in the host environment. Pass only fixture inputs to
    # the Linux app. Starry receives these via prebuild's guest overlay.
    env = {'CODEX_TEST_TOKEN': token, 'CODEX_TEST_SUITE': args.suite}
    if args.platform == 'linux':
        codex = args.codex.absolute()
        if codex.name != 'codex' or ':' in str(codex.parent):
            parser.error('--codex must name the pinned codex beside rg')
        env.update({'PATH': '/usr/bin:/bin', 'CODEX_TEST_BIN_DIR': str(codex.parent),
                    'CODEX_TEST_WORK_DIR': str(output / 'fixture')})
        subprocess.run(['/bin/bash', app / 'prebuild.sh', '--verify-assets', codex.parent],
                       check=True, env=env, timeout=30)
        command = ['/bin/sh', str(app / 'tests/suite.sh')]
        if args.suite in ('all', 'tui', 'interrupt', 'crash'):
            driver = output / 'codex-tui-drive'
            subprocess.run(['cc', '-Wall', '-Wextra', '-Werror', str(app / 'tests/tui.c'),
                            '-lutil', '-o', str(driver)], check=True, timeout=60)
            env['CODEX_TEST_TUI_DRIVER'] = str(driver)
    else:
        env = {**os.environ, **env}
        command = ['cargo', 'xtask', 'starry', 'app', 'qemu', '-t', 'codex-cli',
                   '--arch', 'x86_64', '--qemu-config',
                   str(app / 'qemu-x86_64-regression.toml')]
    prefix = '/' + token
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler_for(scenarios, prefix))
    host = '127.0.0.1' if args.platform == 'linux' else '10.0.2.2'
    env['CODEX_TEST_API_BASE'] = f'http://{host}:{server.server_port}{prefix}'
    for name, scenario in scenarios.items():
        scenario.base_url = f"{env['CODEX_TEST_API_BASE']}/{name}/v1"
    print(f'OUTPUT_DIR={output}', flush=True)
    # Bound shutdown even when a worker is still serving a failed client.
    stopping = threading.Event()
    server.timeout = .2

    def serve():
        while not stopping.is_set():
            server.handle_request()

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()
    try:
        with (output / 'run.log').open('w') as log:
            exit_status, error = run_command(command, env, repo, log, args.platform == 'linux')
    finally:
        stopping.set()
        thread.join(timeout=2)
        server.server_close()
        if thread.is_alive():
            raise RuntimeError('mock server did not stop')

    log_text = (output / 'run.log').read_text(errors='replace')
    markers = set(log_text.splitlines())
    results = {name: summarize_scenario(name, scenario, markers)
               for name, scenario in scenarios.items()}
    error = error or next((scenario.error for scenario in scenarios.values()
                           if scenario.error is not None), None)
    if error is None and exit_status:
        runner_error = re.search(r'^Error: (QEMU timed out after \d+s)$', log_text, re.M)
        error = runner_error[1] if runner_error else f'test command exited with status {exit_status}'
    incomplete = [name for name, result in results.items() if not result['passed']]
    if error is None and incomplete:
        error = f"incomplete scenario(s): {', '.join(incomplete)}"
    if error is None and 'CODEX_REGRESSION_WORKSPACE_PASSED' not in markers:
        error = 'missing suite success marker'
    passed = error is None
    report = {'platform': args.platform, 'suite': args.suite, 'exit_status': exit_status,
              'model_requests': sum(result['model_requests'] for result in results.values()),
              'error': error, 'passed': passed, 'scenarios': results}
    if 'noninteractive' in results:
        report['resource_fetched'] = results['noninteractive']['resource_fetched']
    (output / 'result.json').write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps(report), flush=True)
    if not passed:
        print(log_text[-16000:])
        raise SystemExit(1)
    suite = 'REGRESSION' if args.suite == 'all' else args.suite.upper()
    print(f'CODEX_{suite}_SUITE_PASSED platform={args.platform}')


if __name__ == '__main__':
    main()
