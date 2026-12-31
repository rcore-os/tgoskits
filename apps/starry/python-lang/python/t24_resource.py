#!/usr/bin/env python3
"""t24: resource module basics (Python3.12 stdlib, kernel-facing).

Covers getrlimit queries, soft-limit adjustment within the hard limit,
getrusage for self and reaped children, and the rlimit constants. Kernel
gaps are reported as FAIL (never as a pass), so the script is honest both
on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import errno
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
    # RLIM_INFINITY may surface as -1; never treat it as a tiny finite
    # bound when deciding whether the probe can run.
    if hard != resource.RLIM_INFINITY and hard < 24:
        print("  FAIL NOFILE hard limit too tight to probe safely (capability missing)")
        FAILS.append("NOFILE hard limit too tight to probe safely (capability missing)")
        return
    # RLIM_INFINITY is -1: without the guard this fires first and the
    # infinity-safe target below becomes unreachable.
    if soft != resource.RLIM_INFINITY and soft < 24:
        print("  FAIL NOFILE soft limit too tight to probe safely (capability missing)")
        FAILS.append("NOFILE soft limit too tight to probe safely (capability missing)")
        return
    # Infinity-safe target: never feed RLIM_INFINITY//2 into setrlimit.
    if soft == resource.RLIM_INFINITY or soft > 32:
        target = 32
    else:
        target = soft // 2
    kept = []
    try:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
        new_soft, new_hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        ok(new_soft == target and new_hard == hard,
           "setrlimit lowered only the soft limit")
        # Bounded open loop: at most target+1 attempts, and only an EMFILE
        # refusal counts as evidence that the lowered limit is live.
        emfile = False
        for _ in range(target + 1):
            try:
                kept.append(os.open("/dev/null", os.O_RDONLY))
            except OSError as exc:
                emfile = exc.errno == errno.EMFILE
                break
        ok(emfile, "opening past the lowered limit fails with EMFILE")
        ok(0 < len(kept) <= target,
           "fd count stays within the bounded lowered limit")
    except OSError as e:
        print("  FAIL setrlimit rejected here (%s) (capability missing)" % e)
        FAILS.append("setrlimit rejected here (%s) (capability missing)" % e)
    finally:
        for fd in kept:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
        except OSError:
            pass
        now_soft, now_hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        ok(now_soft == soft and now_hard == hard,
           "soft and hard limits restored to the original values")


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
        print("T24: %d FAILED" % len(FAILS))
        return 1
    print("T24_OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
