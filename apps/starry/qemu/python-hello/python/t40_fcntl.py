#!/usr/bin/env python3
"""t40: fcntl module basics (Python3.12 stdlib, kernel-facing).

Covers descriptor flags (F_GETFD/F_SETFD, FD_CLOEXEC), file status flags
(F_GETFL/F_SETFL with O_NONBLOCK), F_DUPFD duplication and advisory
flock locking on a regular file. Unsupported kernel features are reported
as FAIL (never as a pass), so the script is honest both on the Linux host
and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import errno
import fcntl
import os
import sys
import tempfile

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
        # pipe() may or may not set FD_CLOEXEC depending on the libc; the
        # contract under test is that the flag is readable and writable.
        flags = fcntl.fcntl(r, fcntl.F_GETFD)
        fcntl.fcntl(r, fcntl.F_SETFD, flags | fcntl.FD_CLOEXEC)
        ok(fcntl.fcntl(r, fcntl.F_GETFD) & fcntl.FD_CLOEXEC,
           "FD_CLOEXEC can be set")
        fcntl.fcntl(r, fcntl.F_SETFD, flags & ~fcntl.FD_CLOEXEC)
        ok(not (fcntl.fcntl(r, fcntl.F_GETFD) & fcntl.FD_CLOEXEC),
           "FD_CLOEXEC can be cleared")
        fcntl.fcntl(r, fcntl.F_SETFD, flags)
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


def check_dupfd():
    r, w = os.pipe()
    try:
        new_fd = fcntl.fcntl(r, fcntl.F_DUPFD, 0)
        try:
            ok(new_fd not in (r, w), "F_DUPFD returns a fresh descriptor")
            os.write(w, b"dup")
            data = os.read(new_fd, 8)
            ok(data == b"dup", "duplicated descriptor shares the file description")
        finally:
            os.close(new_fd)
    finally:
        os.close(r)
        os.close(w)


def check_flock():
    # Two independent open()s are required: dup() shares the open file
    # description, and flock ownership is per-description, so a dup'd fd
    # can re-lock without conflicting.
    path = None
    try:
        fd, path = tempfile.mkstemp(prefix="t46_")
        os.close(fd)
        with open(path, "r+b") as a:
            try:
                fcntl.flock(a.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as e:
                if e.errno in (errno.ENOSYS, errno.EOPNOTSUPP, errno.EINVAL):
                    print("  FAIL flock not supported by this kernel (capability missing)")
                    FAILS.append("flock not supported by this kernel (capability missing)")
                    os.unlink(path)
                    return
                raise
            ok(True, "advisory exclusive lock acquired")
            fcntl.flock(a.fileno(), fcntl.LOCK_UN)
            ok(True, "advisory lock released")

            fcntl.flock(a.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            with open(path, "r+b") as b:
                try:
                    fcntl.flock(b.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                    ok(False, "second open conflicts on exclusive lock")
                except OSError:
                    ok(True, "second open conflicts on exclusive lock")
            fcntl.flock(a.fileno(), fcntl.LOCK_UN)
    finally:
        if path:
            try:
                os.unlink(path)
            except OSError:
                pass


def main():
    check_fd_flags()
    check_status_flags_nonblock()
    check_dupfd()
    check_flock()

    if FAILS:
        print("T40: %d FAILED" % len(FAILS))
        return 1
    print("T40_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
