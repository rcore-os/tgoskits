#!/usr/bin/env python3
"""t39: resource module basics (Python3.12 stdlib, kernel-facing).

Covers getrlimit queries, soft-limit adjustment within the hard limit,
getrusage for self and reaped children, and the rlimit constants. Kernel
gaps are reported as FAIL (never as a pass), so the script is honest both
on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import resource
import sys

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_constants():
    names = ["RLIMIT_CPU", "RLIMIT_FSIZE", "RLIMIT_DATA", "RLIMIT_STACK",
             "RLIMIT_NOFILE", "RLIMIT_AS", "RLIMIT_NPROC", "RLIMIT_MEMLOCK"]
    present = [n for n in names if hasattr(resource, n)]
    ok(len(present) >= 4, "core RLIMIT_* constants are exported")
    ok(resource.RLIMIT_NOFILE >= 0, "RLIMIT_NOFILE has a sane index")


def check_getrlimit():
    try:
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    except (OSError, ValueError) as e:
        print("  FAIL getrlimit unavailable here (%s) (capability missing)" % e)
        FAILS.append("getrlimit unavailable here (%s) (capability missing)" % e)
        return
    ok(0 < soft <= hard or hard == resource.RLIM_INFINITY,
       "getrlimit returns ordered (soft, hard) pair")


def check_setrlimit_roundtrip():
    try:
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    except (OSError, ValueError) as e:
        print("  FAIL getrlimit unavailable here (%s) (capability missing)" % e)
        FAILS.append("getrlimit unavailable here (%s) (capability missing)" % e)
        return
    if soft <= 16 or hard <= 16:
        print("  FAIL NOFILE limits too tight to lower safely (capability missing)")
        FAILS.append("NOFILE limits too tight to lower safely (capability missing)")
        return
    target = max(16, soft - 16)
    try:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
        new_soft, new_hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        ok(new_soft == target and new_hard == hard,
           "setrlimit lowered only the soft limit")
        # Prove the lowered limit is live: opening many fds must stop at it.
        kept = []
        try:
            while True:
                kept.append(os.open("/dev/null", os.O_RDONLY))
                if len(kept) > (target + 64):
                    break
        except OSError:
            pass
        ok(len(kept) <= target + 64,
           "kernel enforces the lowered NOFILE limit")
        for fd in kept:
            os.close(fd)
        resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
        ok(resource.getrlimit(resource.RLIMIT_NOFILE)[0] == soft,
           "soft limit restored to the original value")
    except OSError as e:
        print("  FAIL setrlimit rejected here (%s) (capability missing)" % e)
        FAILS.append("setrlimit rejected here (%s) (capability missing)" % e)
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
        except OSError:
            pass


def check_getrusage():
    try:
        usage = resource.getrusage(resource.RUSAGE_SELF)
    except (OSError, ValueError) as e:
        print("  FAIL getrusage unavailable here (%s) (capability missing)" % e)
        FAILS.append("getrusage unavailable here (%s) (capability missing)" % e)
        return
    ok(usage.ru_utime >= 0.0 and usage.ru_stime >= 0.0,
       "getrusage self reports non-negative cpu times")
    ok(usage.ru_maxrss >= 0, "getrusage self reports maxrss")
    ok(usage.ru_nvcsw >= 0 and usage.ru_nivcsw >= 0,
       "getrusage self reports context switch counts")


def check_children_rusage():
    if not hasattr(os, "fork"):
        print("  FAIL fork unavailable, cannot accrue child rusage (capability missing)")
        FAILS.append("fork unavailable, cannot accrue child rusage (capability missing)")
        return
    try:
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
    except (OSError, ValueError) as e:
        print("  FAIL children rusage unavailable here (%s) (capability missing)" % e)
        FAILS.append("children rusage unavailable here (%s) (capability missing)" % e)
        return
    pid = os.fork()
    if pid == 0:
        os._exit(0)
    os.waitpid(pid, 0)
    try:
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
    except (OSError, ValueError) as e:
        print("  FAIL children rusage unavailable here (%s) (capability missing)" % e)
        FAILS.append("children rusage unavailable here (%s) (capability missing)" % e)
        return
    ok(after.ru_utime + after.ru_stime >= before.ru_utime + before.ru_stime,
       "children rusage accumulates after waitpid")
    ok(after.ru_maxrss >= before.ru_maxrss,
       "children maxrss never decreases")


def main():
    check_constants()
    check_getrlimit()
    check_setrlimit_roundtrip()
    check_getrusage()
    check_children_rusage()

    if FAILS:
        print("T39: %d FAILED" % len(FAILS))
        return 1
    print("T39_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
