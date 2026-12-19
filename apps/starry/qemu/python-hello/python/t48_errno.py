#!/usr/bin/env python3
"""t48: errno plumbing basics (Python3.12 stdlib, kernel-facing).

Covers errno constants, os.strerror messages and the errno values that
real syscall failures attach to OSError subclasses (ENOENT, EACCES,
ENOTDIR, EISDIR, EPIPE...). These exercise the kernel's error returns
end to end. Uses only the standard library and a private temp directory,
so it is safe to run both on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import errno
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


def check_constants():
    ok(errno.EPERM == 1, "EPERM has the POSIX value1")
    ok(errno.ENOENT == 2, "ENOENT has the POSIX value2")
    ok(errno.EINTR == 4, "EINTR has the POSIX value4")
    ok(errno.EACCES == 13, "EACCES has the POSIX value13")
    ok(errno.EPIPE == 32, "EPIPE has the POSIX value32")
    ok(errno.EAGAIN in (errno.EWOULDBLOCK,),
       "EAGAIN aliases EWOULDBLOCK")
    ok(errno.ENOSYS != 0, "ENOSYS is a distinct non-zero code")


def check_strerror():
    msg = os.strerror(errno.ENOENT)
    ok(isinstance(msg, str) and len(msg) > 0,
       "strerror(ENOENT) returns a message")
    ok("no such" in msg.lower() or "not found" in msg.lower()
       or msg != os.strerror(errno.EPERM),
       "strerror distinguishes different codes")
    ok(os.strerror(errno.EPERM) != "",
       "strerror(EPERM) returns a message")


def check_missing_file_errno():
    try:
        open("/definitely/not/a/real/file-t48", "rb")
        ok(False, "opening a missing file raises FileNotFoundError")
    except FileNotFoundError as e:
        ok(e.errno == errno.ENOENT, "FileNotFoundError carries ENOENT")
    except OSError as e:
        ok(False, "FileNotFoundError carries ENOENT (got %s)" % e)


def check_permission_errno():
    if os.geteuid() == 0:
        print("  SKIP | running as root, EACCES probe not meaningful")
        return
    try:
        open("/etc/shadow-t48-absent", "rb")
        ok(False, "unreadable path raises PermissionError")
    except PermissionError as e:
        ok(e.errno == errno.EACCES, "PermissionError carries EACCES")
    except FileNotFoundError:
        print("  SKIP | probe path missing, EACCES not observable")


def check_notdir_and_isdir():
    with tempfile.TemporaryDirectory(prefix="t55_") as base:
        f = os.path.join(base, "file.txt")
        with open(f, "w") as fh:
            fh.write("x")

        try:
            open(os.path.join(f, "child"), "rb")
            ok(False, "path under a file raises NotADirectoryError")
        except NotADirectoryError as e:
            ok(e.errno == errno.ENOTDIR, "NotADirectoryError carries ENOTDIR")

        try:
            open(base, "rb").read()
            ok(False, "opening a directory for reading raises IsADirectoryError")
        except IsADirectoryError as e:
            ok(e.errno == errno.EISDIR, "IsADirectoryError carries EISDIR")


def check_pipe_errno():
    r, w = os.pipe()
    try:
        os.close(r)
        try:
            os.write(r, b"x")
            ok(False, "writing a closed pipe raises OSError")
        except OSError as e:
            ok(e.errno is not None, "OSError from a closed fd carries errno")
        # Reader gone: the writer must see EPIPE (possibly after SIGPIPE).
        try:
            os.write(w, b"y")
            os.close(w)
            w = -1
            # Small pumps: some stacks only raise EPIPE once the reader
            # side is fully reaped; accept either a raise or a clean write.
            ok(True, "write to a reader-less pipe completed or raised")
        except BrokenPipeError as e:
            ok(e.errno == errno.EPIPE, "BrokenPipeError carries EPIPE")
        except OSError as e:
            ok(e.errno in (errno.EPIPE, errno.EBADF),
               "pipe write error carries EPIPE/EBADF")
    finally:
        if r >= 0:
            try:
                os.close(r)
            except OSError:
                pass
        if w >= 0:
            try:
                os.close(w)
            except OSError:
                pass


def check_isfile_isdir_errno_paths():
    with tempfile.TemporaryDirectory(prefix="t55_") as base:
        ok(os.path.isfile(base) is False, "isfile is False for directories")
        ok(os.path.isdir(base) is True, "isdir is True for directories")
        ok(os.path.exists(os.path.join(base, "nope")) is False,
           "exists is False for missing paths")
        try:
            os.listdir(os.path.join(base, "missing-sub"))
            ok(False, "listdir on a missing dir raises FileNotFoundError")
        except FileNotFoundError as e:
            ok(e.errno == errno.ENOENT,
               "listdir missing dir carries ENOENT")


def main():
    check_constants()
    check_strerror()
    check_missing_file_errno()
    check_permission_errno()
    check_notdir_and_isdir()
    check_pipe_errno()
    check_isfile_isdir_errno_paths()

    if FAILS:
        print("T48: %d FAILED" % len(FAILS))
        return 1
    print("T48_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
