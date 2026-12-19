#!/usr/bin/env python3
"""t38: mmap module basics (Python3.12 stdlib, kernel-facing).

Covers anonymous mappings (write/read, slicing, seeking, find), file-backed
read-only mappings, shared resizable mappings, memoryview export and
use-after-close errors. Uses only the standard library and a private temp
file, so it is safe to run both on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import mmap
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


def check_anonymous():
    m = mmap.mmap(-1, 4096)
    try:
        # size() is not reliable for anonymous maps on every platform
        # (some libcs fstat the -1 descriptor), so prove the extent with
        # bounds behaviour instead.
        m[4095:4096] = b"z"
        ok(m[4095:4096] == b"z", "last byte of the4096-byte map is writable")
        try:
            m[4096]
            ok(False, "index past the map end raises")
        except (IndexError, ValueError):
            ok(True, "index past the map end raises")

        m[0:5] = b"hello"
        ok(m[0:5] == b"hello", "slice write and read roundtrip")
        ok(m[0] == ord("h"), "single byte read")

        m[100:104] = b"abcd"
        ok(bytes(m[100:104]) == b"abcd", "non-zero offset write/read")

        m.seek(4090)
        m.write(b"xyz")
        ok(m.tell() == 4093, "write advances the position")
        m.seek(0)
        ok(m.read(5) == b"hello", "seek(0) rewinds for reading")

        m.seek(0)
        ok(m.find(b"hello") == 0, "find locates a written pattern")
        ok(m.find(b"missing") == -1, "find returns -1 when absent")

        m.flush()
        ok(True, "flush on an anonymous mapping succeeds")
    finally:
        m.close()


def check_close_semantics():
    m = mmap.mmap(-1, 64)
    m.close()
    try:
        m[0]
        ok(False, "access after close raises ValueError")
    except ValueError:
        ok(True, "access after close raises ValueError")


def check_file_backed():
    payload = b"file-backed-payload"
    with tempfile.TemporaryFile() as f:
        f.write(payload)
        f.flush()
        length = f.seek(0, os.SEEK_END)
        f.seek(0)

        ro = mmap.mmap(f.fileno(), length, access=mmap.ACCESS_READ)
        try:
            ok(ro[:len(payload)] == payload,
               "read-only map exposes the file contents")
        finally:
            ro.close()

        rw = mmap.mmap(f.fileno(), length, access=mmap.ACCESS_WRITE,
                       flags=mmap.MAP_SHARED)
        try:
            rw[0:4] = b"FILE"
            rw.flush()
            ok(rw[0:4] == b"FILE", "shared write map modifies the mapping")
        finally:
            rw.close()

        f.seek(0)
        ok(f.read(4) == b"FILE",
           "shared mapping write reached the underlying file")


def check_resize_and_memoryview():
    with tempfile.TemporaryFile() as f:
        f.write(b"0123456789")
        f.flush()
        m = mmap.mmap(f.fileno(), 10, access=mmap.ACCESS_WRITE,
                      flags=mmap.MAP_SHARED)
        try:
            m.resize(20)
            ok(m.size() == 20, "resize grows a shared mapping")
            m[10:20] = b"abcdefghij"
            ok(m[10:20] == b"abcdefghij", "bytes beyond the old size are usable")

            view = memoryview(m)
            ok(bytes(view[:10]) == b"0123456789",
               "memoryview export sees the mapping")
            view.release()
        finally:
            m.close()


def check_sequential_churn():
    for i in range(5):
        m = mmap.mmap(-1, 1024)
        m[0] = i
        ok(m[0] == i, "mapping churn iteration %d" % i)
        m.close()


def main():
    check_anonymous()
    check_close_semantics()
    check_file_backed()
    check_resize_and_memoryview()
    check_sequential_churn()

    if FAILS:
        print("T38: %d FAILED" % len(FAILS))
        return 1
    print("T38_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
