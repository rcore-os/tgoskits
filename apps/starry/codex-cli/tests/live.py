#!/usr/bin/env python3
"""Opt-in MiMo regression. Use a disposable Linux development container."""
import argparse
import errno
import json
import os
from pathlib import Path
import pty
import re
import secrets
import select
import signal
import subprocess
import sys
import termios
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from mimo import APP, REPO, Session, guest, read_key, relay


def completed_turn(data, reply):
    """Return the last of the two required events, in either delivery order."""
    notice = b'\x1b]9;' + reply
    displayed = notified = False
    # Consume whole OSC sequences, including an unfinished one at the end.
    # The copy of the reply inside a notification is not screen output.
    tokens = rb'\x1b\].*?(?:\x07|\x1b\\|\Z)|' + re.escape(reply)
    for match in re.finditer(tokens, data, re.S):
        if match[0] == reply:
            displayed = True
        elif match[0] in (notice + b'\x07', notice + b'\x1b\\'):
            notified = True
        if displayed and notified:
            return match
    return None


def exercise(master, log):
    # Drive the host terminal so the StarryOS test covers the QEMU serial input
    # path as well as the Codex TUI. Only consume output from the current step.
    pending = b''
    cursor = b'\x1b[6n'

    def send(data):
        if os.write(master, data) != len(data):
            raise OSError('short terminal write')

    def until(pattern, timeout, label):
        nonlocal pending
        deadline = time.monotonic() + timeout
        while True:
            match = pattern(pending) if callable(pattern) else re.search(pattern, pending)
            if match:
                pending = pending[match.end():]
                return match
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([master], [], [], left)[0]:
                raise TimeoutError(f'timed out waiting for {label}')
            try:
                chunk = os.read(master, 65536)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                chunk = b''
            if not chunk:
                raise RuntimeError(f'terminal closed before {label}')
            log.write(chunk)
            for _ in range((pending[-3:] + chunk).count(cursor)):
                send(b'\x1b[1;1R')
            pending += chunk
            if len(pending) > 4 * 1024 * 1024:
                raise RuntimeError(f'too much output before {label}')

    def turn(prompt, reply):
        send(b'\x1b[200~' + prompt + b'\x1b[201~\r')
        until(lambda data: completed_turn(data, reply), 90, reply.decode())

    until(rb'(?m)^CODEX_LIVE_COMPILE_PASSED\r*\n', 900, 'compilation')
    code = until(rb'CODEX_LIVE_CHAT_READY ([a-f0-9]{12})', 30, 'chat input')[1]
    until(rb'OpenAI Codex', 90, 'Codex TUI')
    until(rb'mimo-v2\.6-pro', 30, 'model')
    send(b'\x1b[O')  # Focus out enables turn notifications.
    turn(b'Remember this code for my next message: ' + code +
         b'. No tools. Reply only with Ready and Now joined as one word, preserving case.'
         b' No punctuation.', b'ReadyNow')
    turn(b'Use a shell command to write the code I asked you to remember followed by a newline'
         b' into answer.txt here. Then reply only with File and Saved joined as one word,'
         b' preserving case. No punctuation.', b'FileSaved')
    send(b'/exit')
    until(b'exit Codex', 30, 'exit menu')
    send(b'\r')
    until(rb'(?m)^CODEX_LIVE_CHAT_PASSED\r*\n', 45, 'file comparison')


def run(command, env, output):
    master, slave = pty.openpty()
    try:
        termios.tcsetwinsize(slave, (40, 120))
        with (output / 'run.log').open('xb', buffering=0) as log:
            child = subprocess.Popen(['setsid', '--ctty', *command], cwd=REPO, env=env,
                                     stdin=slave, stdout=slave, stderr=slave)
            os.close(slave)
            slave = None
            try:
                exercise(master, log)
                return child.wait(timeout=30)
            finally:
                if child.poll() is None:
                    for sig in (signal.SIGTERM, signal.SIGKILL):
                        try:
                            os.killpg(child.pid, sig)
                        except ProcessLookupError:
                            child.send_signal(sig)
                        try:
                            child.wait(timeout=5)
                            break
                        except subprocess.TimeoutExpired:
                            continue
                    if child.poll() is None:
                        raise RuntimeError('unable to stop the terminal session')
    finally:
        if slave is not None:
            os.close(slave)
        os.close(master)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--platform', choices=('linux', 'starry'), required=True)
    parser.add_argument('--output-dir', type=Path, required=True)
    args = parser.parse_args()
    linux = args.platform == 'linux'
    session = Session(read_key(parser), 'mimo-v2.6-pro', ('task', 'chat'), limit=24)
    output = args.output_dir.resolve() / secrets.token_hex(8)
    output.mkdir(parents=True, mode=0o700)
    print(f'OUTPUT_DIR={output}', flush=True)
    error = None
    status = 1
    with relay(session, '127.0.0.1' if linux else '10.0.2.2') as base:
        if linux:
            command = ['/bin/sh', APP / 'tests/live.sh', output / 'work', base,
                       REPO / 'target/codex/assets', APP / 'mimo.sh']
            env = {'PATH': '/usr/bin:/bin', 'SHELL': '/bin/sh', 'TERM': 'xterm-256color'}
        else:
            command, env = guest(session, base, 'live', 120, 40)
        try:
            status = run(command, env, output)
        except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            error = str(exc)
    stats = session.stats
    error = session.error or error
    if not error and stats['requests'] != stats['completed']:
        error = 'incomplete model responses'
    if not error and not all(stats['tool_calls'].values()):
        error = 'missing model tool call in task or chat'
    passed = not status and not error
    result = dict(stats, platform=args.platform, status=status, error=error, passed=passed)
    print(json.dumps(result), flush=True)
    (output / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
    if not passed:
        raise SystemExit(1)


if __name__ == '__main__':
    main()
