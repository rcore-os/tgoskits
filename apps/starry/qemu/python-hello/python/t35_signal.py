#!/usr/bin/env python3
"""t35: signal module basics (Python3.12 stdlib, kernel-facing).

Covers handler installation via sigaction, synchronous delivery to self,
SIG_IGN / SIG_DFL dispositions, blocked masks with sigpending, pthread_kill
targeted delivery, kill(pid, 0) existence probes, and fork + waitpid child
reaping. Uses only the standard library, so it is safe to run both on the
Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import signal
import sys
import threading
import time

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_handler_installation(got):
    def handler(signum, frame):
        got.append(signum)

    prev = signal.signal(signal.SIGUSR1, handler)
    ok(prev in (signal.SIG_DFL, signal.SIG_IGN) or callable(prev),
       "sigaction installed SIGUSR1 handler")
    ok(signal.getsignal(signal.SIGUSR1) is handler,
       "getsignal returns the installed handler")
    return handler


def check_synchronous_delivery(got):
    got.clear()
    signal.raise_signal(signal.SIGUSR1)
    ok(got == [signal.SIGUSR1],
       "raise_signal delivered SIGUSR1 to the calling thread")

    got.clear()
    os.kill(os.getpid(), signal.SIGUSR1)
    ok(got == [signal.SIGUSR1], "os.kill delivered SIGUSR1 to self")


def check_ignore_and_default(got):
    signal.signal(signal.SIGUSR1, signal.SIG_IGN)
    got.clear()
    signal.raise_signal(signal.SIGUSR1)
    ok(got == [], "SIG_IGN suppresses delivery")
    ok(signal.getsignal(signal.SIGUSR1) is signal.SIG_IGN,
       "getsignal reports SIG_IGN")

    signal.signal(signal.SIGUSR1, signal.SIG_DFL)
    ok(signal.getsignal(signal.SIGUSR1) is signal.SIG_DFL,
       "getsignal reports SIG_DFL after reset")


def check_mask_and_pending(got, handler):
    signal.signal(signal.SIGUSR1, handler)

    old = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGUSR1})
    ok(signal.SIGUSR1 not in old, "pthread_sigmask returns previous mask")

    got.clear()
    signal.raise_signal(signal.SIGUSR1)
    ok(got == [], "blocked signal is not delivered immediately")

    pending = signal.sigpending()
    ok(signal.SIGUSR1 in pending, "blocked signal shows up in sigpending")

    signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGUSR1})
    ok(got == [signal.SIGUSR1],
       "pending signal delivered on unblock")

    signal.pthread_sigmask(signal.SIG_SETMASK, old)
    current = signal.pthread_sigmask(signal.SIG_BLOCK, set())
    ok(signal.SIGUSR1 not in current,
       "SIG_SETMASK restored the previous mask")


def check_pthread_kill(got, handler):
    signal.signal(signal.SIGUSR1, handler)
    ready = threading.Event()

    def worker():
        ready.set()
        # CPython runs Python-level handlers in the main thread, so just
        # wait long enough for the main thread to process the signal.
        time.sleep(0.5)

    t = threading.Thread(target=worker)
    t.start()
    ready.wait(timeout=2)
    got.clear()
    signal.pthread_kill(t.ident, signal.SIGUSR1)
    t.join(timeout=2)
    time.sleep(0.1)
    ok(got == [signal.SIGUSR1],
       "pthread_kill delivered SIGUSR1 to the target thread")
    ok(not t.is_alive(), "target thread exited cleanly")


def check_kill_probe():
    ok(os.kill(os.getpid(), 0) is None,
       "kill(pid, 0) probes self without delivering a signal")


def check_fork_waitpid():
    if not hasattr(os, "fork"):
        print("  SKIP | fork/waitpid not available on this platform")
        return
    child = os.fork()
    if child == 0:
        os._exit(7)
    pid, status = os.waitpid(child, 0)
    ok(pid == child, "waitpid returned the forked child pid")
    ok(os.WIFEXITED(status) and os.WEXITSTATUS(status) == 7,
       "waitpid reports the child exit status")


def main():
    got = []
    handler = check_handler_installation(got)
    check_synchronous_delivery(got)
    check_ignore_and_default(got)
    check_mask_and_pending(got, handler)
    check_pthread_kill(got, handler)
    check_kill_probe()
    check_fork_waitpid()

    if FAILS:
        print("T35: %d FAILED" % len(FAILS))
        return 1
    print("T35_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
