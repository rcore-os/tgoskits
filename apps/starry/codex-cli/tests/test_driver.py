#!/usr/bin/env python3
"""Linux PTY fixture. No model, network, guest or user configuration required."""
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
    receive(b'second turn')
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
            complete = mode in ('both', 'exit', 'termios')
            self.assertEqual((work / 'second').exists(), complete or mode == 'stale', errors)
            self.assertEqual((work / 'exit_sent').exists(), complete, errors)
            self.assertEqual(child.returncode, 0 if mode == 'both' else 1, errors)
            if mode in ('notification', 'text', 'stale', 'terminate'):
                self.assertIn(b'PTY step failed', errors)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=2)
            child.stderr.close()

    def test_turn_and_cleanup(self):
        sibling = subprocess.Popen(['sleep', '30'])
        try:
            for mode in ('both', 'notification', 'text', 'stale', 'terminate', 'exit', 'termios'):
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
