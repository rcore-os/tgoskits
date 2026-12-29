#!/usr/bin/env python3
"""t25: fcntl module basics (Python3.12 stdlib, kernel-facing).

Covers descriptor flags (F_GETFD/F_SETFD, FD_CLOEXEC) and file status flags
(F_GETFL/F_SETFL with O_NONBLOCK) as Python call forms with their return
values. Pure syscall-level dup/flock semantics are covered by t15 and LTP;
unsupported kernel features are reported as FAIL (never as a pass).

Exit code: 0 iff every check passed.
"""

import errno
import fcntl
import os
import sys

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_fd_flags():
    r, w = os.pipe()
    try:
        # Round-trip FD_CLOEXEC through three observable states. Every
        # transition is read back, so a kernel that silently ignores one of
        # the F_SETFD writes cannot pass by leaving a lucky bit behind.
        original = fcntl.fcntl(r, fcntl.F_GETFD)
        fcntl.fcntl(r, fcntl.F_SETFD, original & ~fcntl.FD_CLOEXEC)
        ok(not (fcntl.fcntl(r, fcntl.F_GETFD) & fcntl.FD_CLOEXEC),
           "FD_CLOEXEC can be cleared")
        fcntl.fcntl(r, fcntl.F_SETFD, original | fcntl.FD_CLOEXEC)
        ok(fcntl.fcntl(r, fcntl.F_GETFD) & fcntl.FD_CLOEXEC,
           "FD_CLOEXEC can be set")
        fcntl.fcntl(r, fcntl.F_SETFD, original)
        ok(fcntl.fcntl(r, fcntl.F_GETFD) == original,
           "FD_CLOEXEC restored to the original value")
    finally:
        os.close(r)
        os.close(w)


def check_status_flags_nonblock():
    r, w = os.pipe()
    try:
        before = fcntl.fcntl(r, fcntl.F_GETFL)
        ok(not (before & os.O_NONBLOCK),
           "pipe descriptors start in blocking mode")
        fcntl.fcntl(r, fcntl.F_SETFL, before | os.O_NONBLOCK)
        after = fcntl.fcntl(r, fcntl.F_GETFL)
        ok(after & os.O_NONBLOCK, "O_NONBLOCK can be set via F_SETFL")
        try:
            os.read(r, 1)
            ok(False, "nonblocking read on an empty pipe raises")
        except OSError as e:
            ok(e.errno in (errno.EAGAIN, errno.EWOULDBLOCK),
               "nonblocking read on an empty pipe raises EAGAIN")
        fcntl.fcntl(r, fcntl.F_SETFL, before)
        ok(not (fcntl.fcntl(r, fcntl.F_GETFL) & os.O_NONBLOCK),
           "O_NONBLOCK cleared again")
    finally:
        os.close(r)
        os.close(w)


def main():
    check_fd_flags()
    check_status_flags_nonblock()

    if FAILS:
        print("T25: %d FAILED" % len(FAILS))
        return 1
    print("T25_OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
