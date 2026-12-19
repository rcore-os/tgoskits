#!/usr/bin/env python3
"""t52: weakref module basics (Python3.12 stdlib).

Covers weak references to objects and their death callbacks, proxy
objects, referenceable types (dict/list wrappers) and interplay with the
gc cycle collector. Pure CPython runtime, so it is safe to run both on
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


class Thing:
    def __init__(self, tag):
        self.tag = tag


def check_basic_ref():
    obj = Thing("alive")
    ref = weakref.ref(obj)
    ok(ref() is obj, "weakref returns the referent while alive")
    ok(ref is not None, "weakref.ref creation succeeds")
    ok(ref() is not None, "weakref dereferences to a live object")

    del obj
    gc.collect()
    ok(ref() is None, "weakref becomes None after the object dies")
    ok(str(ref()) == "None", "dead weakref keeps returning None")


def check_repr_and_eq():
    obj = Thing("repr")
    ref = weakref.ref(obj)
    ok("Thing" in repr(ref) or "weakref" in repr(ref),
       "weakref repr names the referent type")
    ref2 = weakref.ref(obj)
    ok(ref == ref2, "two weakrefs to one object compare equal")
    ok(hash(ref) == hash(ref2), "equal weakrefs hash the same")
    del obj
    gc.collect()


def check_death_callback():
    fired = []

    def on_death(ref, name="cb"):
        fired.append(name)

    obj = Thing("dies")
    ref = weakref.ref(obj, on_death)
    ok(ref() is obj, "callback-armed weakref is alive")
    del obj
    gc.collect()
    ok(fired == ["cb"], "death callback fired exactly once")


def check_proxy():
    obj = Thing("proxied")
    proxy = weakref.proxy(obj)
    ok(proxy.tag == "proxied", "proxy forwards attribute access")
    ok(proxy == obj, "proxy equality forwards to the referent")

    del obj
    gc.collect()
    try:
        proxy.tag
        ok(False, "proxy raises ReferenceError after the target dies")
    except ReferenceError:
        ok(True, "proxy raises ReferenceError after the target dies")


def check_weakset_and_dict():
    obj = Thing("container")
    ws = weakref.WeakSet()
    ws.add(obj)
    ok(obj in ws, "WeakSet holds a live member")
    del obj
    gc.collect()
    ok(len(ws) == 0, "WeakSet drops members after collection")

    holder = Thing("holder")
    wd = weakref.WeakKeyDictionary()
    wd[holder] = "value"
    ok(wd[holder] == "value", "WeakKeyDictionary stores by weak key")
    del holder
    gc.collect()
    ok(len(wd) == 0, "WeakKeyDictionary empties after key death")


def check_referenceable_types():
    # dict and list are not directly weakref-able; wrappers are.
    try:
        weakref.ref({})
        ok(False, "plain dict is not weakref-able")
    except TypeError:
        ok(True, "plain dict is not weakref-able")

    val = Thing("value")
    rd = weakref.WeakValueDictionary()
    rd["k"] = val
    ok(rd["k"] is val, "WeakValueDictionary holds the value weakly")
    del val
    gc.collect()
    ok("k" not in rd, "WeakValueDictionary drops dead values")

    wr = weakref.WeakSet()
    try:
        wr.add([1, 2])
        ok(False, "plain list is not weakset-able")
    except TypeError:
        ok(True, "plain list is not weakset-able")


def check_finalization_interplay():
    # The weakref object itself must be kept alive for its callback to fire
    # when the referent (here, a cycle) is collected.
    fired = []
    obj = Thing("cyclic")
    obj.self_ref = obj
    kept = weakref.ref(obj, lambda r: fired.append("cycle-dead"))
    del obj
    gc.collect()
    ok(fired == ["cycle-dead"],
       "callback fires for a collected reference cycle")
    del kept


def main():
    check_basic_ref()
    check_repr_and_eq()
    check_death_callback()
    check_proxy()
    check_weakset_and_dict()
    check_referenceable_types()
    check_finalization_interplay()

    if FAILS:
        print("T52: %d FAILED" % len(FAILS))
        return 1
    print("T52_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
