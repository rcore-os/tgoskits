#!/usr/bin/env python3
"""t43: threading module basics (Python3.12 stdlib, kernel-facing).

Covers thread creation and joining, Lock/RLock mutual exclusion under
contention, Event signaling, Condition wait/notify and timed acquire
timeouts. These exercise clone/futex style kernel synchronization. Uses
only the standard library, so it is safe to run both on the Linux host
and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import threading
import time

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_thread_lifecycle():
    results = []

    def worker(n):
        results.append(n * 2)

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=5)
    ok(sorted(results) == [0, 2, 4, 6],
       "four threads ran and joined with their results")
    ok(all(not t.is_alive() for t in threads),
       "no worker thread outlived join")


def check_lock_mutual_exclusion():
    lock = threading.Lock()
    counter = [0]
    iterations =200

    def worker():
        for _ in range(iterations):
            with lock:
                current = counter[0]
                # Widen the race window without dropping the lock.
                counter[0] = current + 1

    threads = [threading.Thread(target=worker) for _ in range(3)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=10)
    ok(counter[0] == 3 * iterations,
       "Lock serialises writers (counter is exact)")


def check_lock_timeout_and_release():
    lock = threading.Lock()
    lock.acquire()
    ok(not lock.acquire(blocking=False),
       "non-blocking acquire fails on a held lock")
    start = time.monotonic()
    ok(not lock.acquire(timeout=0.2),
       "timed acquire gives up after the timeout")
    ok(time.monotonic() - start >= 0.15,
       "timed acquire waited roughly the requested time")
    lock.release()
    ok(lock.acquire(blocking=False), "lock is acquirable after release")
    lock.release()


def check_rlock():
    rlock = threading.RLock()
    with rlock:
        with rlock:
            ok(True, "RLock supports re-entry by the same thread")
    ok(rlock.acquire(blocking=False), "RLock fully released after nesting")
    rlock.release()


def check_event():
    event = threading.Event()
    ok(not event.is_set(), "Event starts unset")
    seen = []

    def waiter():
        event.wait(timeout=5)
        seen.append(event.is_set())

    t = threading.Thread(target=waiter)
    t.start()
    time.sleep(0.05)
    event.set()
    t.join(timeout=5)
    ok(seen == [True], "Event wakes the waiter after set()")

    event.clear()
    ok(not event.is_set(), "Event.clear() resets the flag")


def check_condition():
    cond = threading.Condition()
    order = []

    def consumer():
        with cond:
            while not order:
                cond.wait(timeout=5)
            order.append("consumed")

    t = threading.Thread(target=consumer)
    t.start()
    time.sleep(0.05)
    with cond:
        order.append("produced")
        cond.notify()
    t.join(timeout=5)
    ok(order == ["produced", "consumed"],
       "Condition wait/notify hands off in order")


def check_thread_names_and_ids():
    t = threading.Thread(name="t43-worker", target=lambda: None)
    ok(t.name == "t43-worker", "thread carries its name")
    t.start()
    t.join(timeout=5)
    ok(isinstance(t.ident, int) and t.ident > 0,
       "thread receives a positive ident after start")
    ok(t.native_id is None or t.native_id > 0,
       "native_id is either unset or positive")


def main():
    check_thread_lifecycle()
    check_lock_mutual_exclusion()
    check_lock_timeout_and_release()
    check_rlock()
    check_event()
    check_condition()
    check_thread_names_and_ids()

    if FAILS:
        print("T43: %d FAILED" % len(FAILS))
        return 1
    print("T43_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    import sys
    sys.exit(main())
