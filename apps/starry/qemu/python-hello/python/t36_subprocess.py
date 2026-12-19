#!/usr/bin/env python3
"""t36: subprocess module basics (Python3.12 stdlib, kernel-facing).

Covers exec-based child spawning, stdout/stderr capture, exit-code
propagation, environment and cwd passing, pipe I/O, timeout enforcement
and signal-killed children. Every child is a self-contained
`sys.executable -c ...` invocation, so no external binaries are required
and the script is safe to run both on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import signal
import subprocess
import sys
import tempfile
import time

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def run_py(code, **kwargs):
    return subprocess.run([sys.executable, "-c", code], **kwargs)


def check_basic_capture():
    r = run_py("print('hello-t36')", capture_output=True, text=True)
    ok(r.returncode == 0, "run() returns exit code 0")
    ok(r.stdout.strip() == "hello-t36", "run() captured stdout")

    r = run_py("import sys; print('to-err', file=sys.stderr)",
               capture_output=True, text=True)
    ok(r.returncode == 0 and r.stderr.strip() == "to-err",
       "run() captured stderr separately")

    out = subprocess.check_output([sys.executable, "-c", "print(6*7)"],
                                  text=True)
    ok(out.strip() == "42", "check_output returns stdout")

    try:
        subprocess.check_call([sys.executable, "-c", "raise SystemExit(3)"])
        ok(False, "check_call raises on nonzero exit")
    except subprocess.CalledProcessError as e:
        ok(e.returncode == 3, "check_call raises on nonzero exit")


def check_returncodes():
    r = run_py("import os; os._exit(42)")
    ok(r.returncode == 42, "child exit code propagates as returncode")

    r = run_py("import os, signal; os.kill(os.getpid(), signal.SIGKILL)")
    ok(r.returncode == -signal.SIGKILL,
       "signal-killed child reports negative returncode")

    code = subprocess.call([sys.executable, "-c", "raise SystemExit(5)"])
    ok(code == 5, "call() returns the child exit code")


def check_env_and_cwd():
    r = run_py("import os; print(os.environ.get('T42VAR', 'missing'))",
               env=dict(os.environ, T42VAR="yes"), capture_output=True,
               text=True)
    ok(r.stdout.strip() == "yes", "env= reaches the child process")

    with tempfile.TemporaryDirectory(prefix="t42_") as td:
        r = run_py("import os; print(os.getcwd())", cwd=td,
                   capture_output=True, text=True)
        ok(os.path.samefile(r.stdout.strip(), td),
           "cwd= changes the child working directory")


def check_pipes():
    r = run_py(
        "import sys; data = sys.stdin.read().upper(); print(data)",
        input="pipe-data", capture_output=True, text=True)
    ok(r.returncode == 0 and r.stdout.strip() == "PIPE-DATA",
       "stdin=PIPE feeds data into the child")

    p = subprocess.Popen([sys.executable, "-c", "print('popen-out')"],
                         stdout=subprocess.PIPE, text=True)
    out, _ = p.communicate(timeout=10)
    ok(p.returncode == 0 and out.strip() == "popen-out",
       "Popen communicate() collects stdout and exit code")


def check_timeout():
    start = time.monotonic()
    try:
        run_py("import time; time.sleep(30)", timeout=1)
        ok(False, "timeout= raises TimeoutExpired")
    except subprocess.TimeoutExpired:
        elapsed = time.monotonic() - start
        ok(1.0 <= elapsed < 15.0,
           "timeout= raises TimeoutExpired within budget")
    # The killed child must be fully reaped (no zombies left behind).
    r = run_py("print('after-timeout')")
    ok(r.returncode == 0, "process usable after a timeout kill")


def check_sequential_churn():
    codes = [0, 1, 2]
    results = [run_py("import sys; sys.exit(%d)" % c).returncode
               for c in codes]
    ok(results == codes, "sequential children keep their exit codes")


def main():
    check_basic_capture()
    check_returncodes()
    check_env_and_cwd()
    check_pipes()
    check_timeout()
    check_sequential_churn()

    if FAILS:
        print("T36: %d FAILED" % len(FAILS))
        return 1
    print("T36_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
