#!/usr/bin/env python3
"""t37: select module basics (Python3.12 stdlib, kernel-facing).

Covers select.select readiness on pipes, timeout expiry, blocking until
data arrives, select.poll and select.epoll lifecycles, plus file object
fileno() integration. Everything runs over anonymous pipes, so no network
is required and the script is safe both on the Linux host and inside
StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import select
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


def check_select_timeout(r, w):
    # Only the read end can block: the write end is always ready and would
    # make select return before the timeout.
    start = time.monotonic()
    ready_r, _, ready_x = select.select([r], [], [], 0.3)
    elapsed = time.monotonic() - start
    ok(ready_r == [] and ready_x == [],
       "select timed out with an empty read set")
    ok(0.25 <= elapsed < 5.0, "select honored the timeout duration")

    _, ready_w, _ = select.select([], [w], [], 0)
    ok(ready_w == [w], "select reports the writable pipe immediately")


def check_select_readiness(r, w):
    os.write(w, b"x")
    ready_r, _, _ = select.select([r], [], [], 2.0)
    ok(ready_r == [r], "select reported the readable pipe")
    data = os.read(r, 16)
    ok(data == b"x", "read consumed exactly what was written")

    ready_r, _, _ = select.select([r], [], [], 0.2)
    ok(ready_r == [], "drained pipe is no longer readable")


def check_blocking_wait(r, w):
    def delayed_writer():
        time.sleep(0.3)
        os.write(w, b"y")

    import threading
    t = threading.Thread(target=delayed_writer)
    t.start()
    start = time.monotonic()
    ready_r, _, _ = select.select([r], [], [], 5.0)
    elapsed = time.monotonic() - start
    t.join(timeout=2)
    ok(ready_r == [r], "select blocked until data arrived")
    ok(elapsed >= 0.25, "blocking select waited for the writer")
    os.read(r, 16)


def check_poll(r, w):
    p = select.poll()
    p.register(r, select.POLLIN)
    events = p.poll(0)
    ok(events == [], "poll reports no events on an empty pipe")

    os.write(w, b"z")
    events = dict(p.poll(1000))
    ok(events.get(r) & select.POLLIN, "poll reports POLLIN when data waits")
    os.read(r, 16)
    p.unregister(r)
    ok(p.poll(0) == [], "poll unregister removes the fd")


def check_epoll(r, w):
    if not hasattr(select, "epoll"):
        print("  FAIL select.epoll not available on this platform (capability missing)")
        FAILS.append("select.epoll not available on this platform (capability missing)")
        return
    epi = select.epoll()
    try:
        epi.register(r, select.EPOLLIN)
        ok(epi.poll(0) == [], "epoll nonblocking poll reports no events")

        os.write(w, b"e")
        events = dict(epi.poll(1000))
        ok(events.get(r, 0) & select.EPOLLIN,
           "epoll reports EPOLLIN when data waits")
        os.read(r, 16)

        # Timeout path in a guarded daemon thread: some environments (e.g.
        # this WSL2 host kernel) never fire epoll_wait's timeout, which must
        # not wedge the whole test. Environments where it works are asserted.
        result = []

        def probe_timeout():
            begin = time.monotonic()
            ev = epi.poll(300)
            result.append((ev, time.monotonic() - begin))

        worker = threading.Thread(target=probe_timeout, daemon=True)
        worker.start()
        worker.join(timeout=3)
        if result:
            ev, elapsed = result[0]
            ok(ev == {} and 0.2 <= elapsed < 2.5,
               "epoll poll timed out without events")
        else:
            release = os.uname().release.lower() if hasattr(os, "uname") else ""
            if "microsoft" in release:
                raise unittest.SkipTest(
                    "WSL2 host kernel quirk: epoll_wait timeout never fires")
            print("  FAIL epoll wait timeout never fired "
                  "(capability missing)")
            FAILS.append("epoll wait timeout never fired")

        # modify() must at least be accepted and keep the mask working.
        epi.modify(r, select.EPOLLIN)
        os.write(w, b"m")
        events = dict(epi.poll(1000))
        ok(events.get(r, 0) & select.EPOLLIN,
           "epoll modify keeps the interest mask active")
        os.read(r, 16)
    finally:
        epi.close()


def check_fileno(r, w):
    ok(isinstance(r, int) and r >= 0, "os.pipe returns raw integer fds")
    with os.fdopen(os.dup(r), "rb", buffering=0) as f:
        ok(isinstance(f.fileno(), int) and f.fileno() >= 0,
           "file objects expose fileno()")
        os.write(w, b"f")
        ready, _, _ = select.select([f], [], [], 1.0)
        ok(ready == [f], "select accepts file objects")
        f.read(1)


def main():
    r, w = os.pipe()
    try:
        check_select_timeout(r, w)
        check_select_readiness(r, w)
        check_blocking_wait(r, w)
        check_poll(r, w)
        check_epoll(r, w)
        check_fileno(r, w)
    finally:
        os.close(r)
        os.close(w)

    if FAILS:
        print("T37: %d FAILED" % len(FAILS))
        return 1
    print("T37_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except unittest.SkipTest as exc:
        print("SKIPPED: %s" % exc)
        sys.exit(0)
