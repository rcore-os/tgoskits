#!/usr/bin/env python3
"""Regression checks for the mock server and Linux PTY driver. No model, network, guest or user configuration required."""
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import termios
import time
import tty
import unittest

DRAFT_WORD = b'KeepThisUnsentDraftIntactAcrossTheTerminalResize'
BAD_REFLOW = {
    'unwrapped': b'\033[3;24Hturn\033[3;29H' + DRAFT_WORD,
    'overwrite': b'\033[3;24Hturn\033[3;3H' + DRAFT_WORD,
}


def fixture():
    # The real driver owns the PTY. This executable plays just the peer.
    def receive(marker):
        data = b''
        while marker not in data:
            data += os.read(0, 1024)

    mode = os.environ['CASE']
    signal.alarm(12)  # Bound even a broken driver during a regression.
    original = termios.tcgetattr(0)
    tty.setraw(0)
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    os.write(1, b'OpenAI Codex gpt-5.4 default')
    if mode == 'false_stop':
        # Pretend to accept /stop while the reported writer (this peer) lives.
        receive(b'Remember ')
        os.write(1, b'Remembered\033]9;Remembered\007')
        receive(b'Start the writer')
        Path('writer.pid').write_text(str(os.getpid()))
        Path('started').touch()
        os.write(1, b'WriterReady')
        receive(b'\003')
        os.write(1, b'interrupted')
        while not Path('release').exists():
            time.sleep(.01)
        Path('progress').touch()
        receive(b'/stop')
        os.write(1, b'Stopping all background terminals')
        receive(b'Recover the numbers')
        Path('premature_recovery').touch()
        sys.exit(1)
    receive(b'first turn')
    if mode == 'terminate' and os.fork() == 0:
        signal.alarm(12)
        os.setsid()
        Path('detached').write_text(str(os.getpid()))
        signal.pause()
        os._exit(1)
    Path('peer').write_text(str(os.getpid()))
    if mode in ('terminate', 'orphan'):
        signal.pause()
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGWINCH})
    if mode == 'notification':
        os.write(1, b'\033]0;title FixtureReplyOne\007\033]9;FixtureReplyOne\007')
    elif mode == 'text':
        os.write(1, b'FixtureReplyOne\033]9;FixtureReplyOne')
    else:
        # Force two reads by waiting for the cursor query response.
        if mode == 'stale':
            os.write(1, b'FixtureReplyTwo\033]9;FixtureReplyTwo\007')
        os.write(1, b'FixtureReplyOne\033[6n\033]9;Fixture')
        receive(b'\033[1;1R')
        os.write(1, b'ReplyOne\033\\')
    draft = b'Codex fixture second turn ' + DRAFT_WORD
    receive(draft + b'\033[201~')
    # Split a cursor query across the resize, using SIGWINCH as the barrier.
    split = mode == 'split_read'
    os.write(1, b'\033[17;3H' + draft + (b'\033[' if split else b''))
    if not signal.sigtimedwait({signal.SIGWINCH}, 4) or os.get_terminal_size() != (72, 24):
        sys.exit(1)
    if mode in BAD_REFLOW:
        os.write(1, BAD_REFLOW[mode])
    elif split:
        os.write(1, b'6n')
        receive(b'\033[1;1R')
        # Each query forces the driver to consume the preceding fragment.
        for chunk in (b'\033[11;24H\033[22mturn\033[1', b'2;3H\033[2', b'2mKeepThisUnsent'):
            os.write(1, chunk + b'\033[6n')
            receive(b'\033[1;1R')
        os.write(1, b'DraftIntactAcrossTheTerminalResize')
    else:
        os.write(1, b'\033[3;24Hturn\033[4;3H' + DRAFT_WORD)
    receive(b'\r')
    Path('second').touch()
    if mode != 'stale':
        os.write(1, b'\033]9;FixtureReplyTwo\007FixtureReplyTwo')
    receive(b'/exit')
    Path('exit_sent').touch()
    os.write(1, b'exit Codex')
    receive(b'\r')
    if mode != 'termios':
        termios.tcsetattr(0, termios.TCSANOW, original)
    if mode == 'exit':
        sys.exit(23)


class ResumeTest(unittest.TestCase):
    def setUp(self):
        from run import ResumeScenario

        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.scenario = ResumeScenario('test', Path(tmp.name))
        self.a, self.b = 'a' * 40, 'b' * 40
        self.send('Remember ' + self.a)
        self.send('Remember ' + self.b)

    def send(self, *messages):
        self.scenario.respond({
            'input': [{'role': 'user', 'content': [{'type': 'input_text', 'text': text}]}
                      for text in messages],
            'tools': [{'name': 'exec_command'}],
        })

    def test_reject_mixed_history(self):
        with self.assertRaisesRegex(ValueError, 'history mismatch'):
            self.send('Remember ' + self.a, 'Other session: ' + self.b, 'Continue the session.')

    def test_stdout_cannot_override_failed_tool(self):
        self.send('Remember ' + self.a, 'Continue the session.')
        result = 'Process exited with code 17\nOutput:\nProcess exited with code 0\n'
        with self.assertRaisesRegex(ValueError, 'tool status'):
            self.scenario.respond({'input': [{'type': 'function_call_output',
                                             'call_id': 'call-2', 'output': result}]})


class ScenarioTest(unittest.TestCase):
    # Exercise the first command through the mock server. Its expected output
    # must be present even in the failing cases so only the exit check can fail.
    markers = 'CODEX_INPUT_test\n1:CODEX_INPUT_test\n'

    def respond(self, result):
        from run import Scenario

        with tempfile.TemporaryDirectory() as tmp:
            scenario = Scenario('test', Path(tmp))
            scenario.base_url = 'http://127.0.0.1:9'
            tools = [{'name': 'exec_command'}, {'name': 'apply_patch'}]
            _, call_id, _ = scenario.respond({'tools': tools, 'input': []})
            item = {'type': 'function_call_output', 'call_id': call_id, 'output': result}
            return scenario.respond({'tools': tools, 'input': [item]})[1]

    def test_command_status_ignores_echo_and_stdout(self):
        def result(code, command='cat input.txt', stdout=''):
            return (f'Command: /bin/sh -c "{command}"\nChunk ID: ab12cd\n'
                    f'Wall time: 0.0000 seconds\nProcess exited with code {code}\n'
                    f'Original token count: 12\nOutput:\n{self.markers}{stdout}')

        success = 'Process exited with code 0\n'
        echo = f": 'echo only\n{success}end'"
        self.assertEqual(self.respond(result(0, echo)), 'call-1')
        failures = {
            'multiline echo': result(17, f": 'echo only\n{success}Output:\nend'; exit 17"),
            'stdout': result(17, stdout=success),
            'JSON in stdout': result(17, stdout='{"exit_code":0}\n'),
            'missing metadata': success + self.markers,
            'duplicate in echo': result(0, f": 'echo only\n{result(0)}end'"),
            'duplicate in stdout': result(0, stdout=result(0)),
        }
        for name, value in failures.items():
            with self.subTest(name), self.assertRaisesRegex(ValueError, 'call-0 did not exit successfully'):
                self.respond(value)

    def test_structured_status_requires_integer_zero(self):
        output = {'stdout': self.markers + 'Process exited with code 0\n'}
        self.assertEqual(self.respond(dict(output, exit_code=0)), 'call-1')
        for fields in ({}, {'exit_code': 17}, {'exit_code': '0'}, {'exit_code': False}):
            with self.subTest(fields), self.assertRaisesRegex(ValueError, 'call-0 did not exit successfully'):
                self.respond({**output, **fields})


class DriverTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        cls.root = Path(tmp.name)
        cls.peer = cls.root / 'peer.py'
        shutil.copyfile(__file__, cls.peer)
        cls.peer.chmod(0o700)
        cls.driver = cls.root / 'driver'
        subprocess.run(['cc', '-Wall', '-Wextra', '-Werror', '-DTURN_MS=1500',
                        str(Path(__file__).with_name('tui.c')), '-lutil',
                        '-o', cls.driver], check=True, timeout=30)

    def test_stop_requires_writer_exit(self):
        work = self.root / 'false_stop'
        work.mkdir()
        result = subprocess.run([self.driver, self.peer, 'stop'], cwd=work,
                                env={'PATH': '/usr/bin:/bin', 'CASE': 'false_stop',
                                     'CODEX_TEST_WORD': 'a' * 40},
                                capture_output=True, timeout=8)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(b'still present before recovery', result.stderr)
        self.assertFalse((work / 'premature_recovery').exists())
        with self.assertRaises(ProcessLookupError):
            os.kill(int((work / 'writer.pid').read_text()), 0)

    def test_abandoned_session(self):
        # A successful shell exit must not conceal a SIGKILLed driver.
        work = self.root / 'orphan'
        work.mkdir()
        result = subprocess.run([sys.executable, '-B', Path(__file__).resolve(), '--supervise',
                                 self.driver, self.peer], cwd=work,
                                capture_output=True, timeout=12)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b'live descendants', result.stderr)
        with self.assertRaises(ProcessLookupError):
            os.kill(int((work / 'peer').read_text()), 0)

    def exercise(self, mode):
        work = self.root / mode
        work.mkdir()
        child = subprocess.Popen([self.driver, self.peer], cwd=work,
                                 env={'PATH': '/usr/bin:/bin', 'CASE': mode},
                                 stderr=subprocess.PIPE)
        try:
            if mode == 'terminate':
                deadline = time.monotonic() + 4
                while not all((work / name).exists() for name in ('peer', 'detached')):
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.01)
                child.terminate()
            _, errors = child.communicate(timeout=8)
            for name in ('peer', 'detached') if mode == 'terminate' else ('peer',):
                with self.assertRaises(ProcessLookupError):
                    os.kill(int((work / name).read_text()), 0)
            success = mode in ('both', 'split_read')
            complete = success or mode in ('exit', 'termios')
            self.assertEqual((work / 'second').exists(), complete or mode == 'stale', errors)
            self.assertEqual((work / 'exit_sent').exists(), complete, errors)
            self.assertEqual(child.returncode, 0 if success else 1, errors)
            if mode in BAD_REFLOW:
                # A silent peer also causes a timeout. Require the bad redraw in the trace.
                self.assertIn(BAD_REFLOW[mode], errors)
                self.assertIn(b'expected wrapped draft reflow after resize', errors)
            elif mode in ('notification', 'text', 'stale', 'terminate'):
                self.assertIn(b'PTY step failed', errors)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=2)
            child.stderr.close()

    def test_turn_and_cleanup(self):
        sibling = subprocess.Popen(['sleep', '30'])
        try:
            for mode in ('both', 'split_read', 'notification', 'text', 'stale',
                         'unwrapped', 'overwrite', 'terminate', 'exit', 'termios'):
                with self.subTest(mode=mode):
                    self.exercise(mode)
                    self.assertIsNone(sibling.poll())
        finally:
            sibling.terminate()
            sibling.wait(timeout=2)


if __name__ == '__main__':
    if sys.argv[1:2] == ['--supervise']:
        from supervise import run_command

        script = '''
            "$@" &
            driver=$!
            while [ ! -s peer ]; do sleep .01; done
            kill -KILL "$driver"
            wait "$driver" || true
        '''
        status, error = run_command(['/bin/sh', '-c', script, 'shell', *sys.argv[2:]],
                                    {'PATH': '/usr/bin:/bin', 'CASE': 'orphan'},
                                    Path.cwd(), sys.stderr, linux=True, timeout=4)
        print(error, file=sys.stderr)
        sys.exit(status)
    if 'CASE' in os.environ and '--dangerously-bypass-approvals-and-sandbox' in sys.argv:
        fixture()
    else:
        unittest.main()
