#!/usr/bin/env python3
"""t51: gc module basics (Python3.12 stdlib).

Covers collector enable/disable state, collect() roundtrips, garbage
reclamation of reference cycles, object tracking via get_referents and
the GC thresholds. Pure CPython runtime, so it is safe to run both on
the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import gc
import sys
import weakref

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


class Node:
    def __init__(self):
        self.peer = None


def check_enabled_state():
    ok(gc.isenabled(), "gc starts enabled")
    gc.disable()
    ok(not gc.isenabled(), "gc.disable() stops the collector")
    gc.enable()
    ok(gc.isenabled(), "gc.enable() restarts the collector")


def check_collect_roundtrip():
    collected = gc.collect()
    ok(isinstance(collected, int) and collected >= 0,
       "collect() returns a non-negative count")
    ok(gc.collect() >= 0, "collect() is repeatable")


def check_cycle_reclamation():
    # Build a cycle, drop it, collect, and prove it went away.
    holder = {}
    a = Node()
    b = Node()
    a.peer = b
    b.peer = a
    holder["keep"] = a
    ref = weakref.ref(a)
    ok(ref() is not None, "cyclic object is alive while referenced")

    del holder["keep"]
    del a
    del b
    # A reference cycle keeps itself alive through refcounting alone; only
    # the collector can reclaim it.
    ok(ref() is not None, "cycle survives plain del (refcount can't free it)")
    gc.collect()
    ok(ref() is None, "collector reclaimed the cycle")


def check_get_referents():
    obj = {"key": [1, 2, 3]}
    referents = gc.get_referents(obj)
    ok(obj in referents or any(r is obj["key"] for r in referents),
       "get_referents exposes the dict value list")

    plain = object()
    ok(gc.get_referents(plain) == [],
       "plain object has no referents")


def test_object_tracking():
    class Tracked:
        pass

    t = Tracked()
    ok(t in gc.get_objects(), "tracked instances appear in get_objects()")
    del t
    gc.collect()


def check_thresholds():
    th = gc.get_threshold()
    ok(len(th) == 3 and all(isinstance(x, int) and x > 0 for x in th),
       "gc thresholds are three positive integers")

    old = gc.get_threshold()
    try:
        gc.set_threshold(500, 10, 10)
        ok(gc.get_threshold() == (500, 10, 10),
           "gc.set_threshold applies new values")
    finally:
        gc.set_threshold(*old)
        ok(gc.get_threshold() == old, "gc thresholds restored")


def check_stats_and_freeze():
    stats = gc.get_stats()
    ok(isinstance(stats, list) and len(stats) >= 1,
       "get_stats returns per-generation records")
    ok(all("collections" in s and "collected" in s for s in stats),
       "each generation record exposes counters")

    before = gc.get_stats()[0]["collections"]
    gc.collect()
    ok(gc.get_stats()[0]["collections"] >= before,
       "generation0 collection count never decreases")


def main():
    check_enabled_state()
    check_collect_roundtrip()
    check_cycle_reclamation()
    check_get_referents()
    test_object_tracking()
    check_thresholds()
    check_stats_and_freeze()

    if FAILS:
        print("T51: %d FAILED" % len(FAILS))
        return 1
    print("T51_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
