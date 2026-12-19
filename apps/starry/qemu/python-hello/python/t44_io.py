#!/usr/bin/env python3
"""t44: io module basics (Python3.12 stdlib, kernel-facing).

Covers io.FileIO raw descriptor operations (open/read/write/seek/close
semantics), BufferedReader/Writer wrapping, TextIOWrapper newline
handling and BytesIO in-memory streams. Uses only the standard library
and a private temp file, so it is safe to run both on the Linux host and
inside StarryOS.

Exit code: 0 iff every check passed.
"""

import io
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


def check_fileio_raw():
    with tempfile.TemporaryFile() as tmp:
        fd = os.dup(tmp.fileno())
        raw = io.FileIO(fd, "w+")
        try:
            n = raw.write(b"raw-payload-data")
            ok(n == len(b"raw-payload-data"), "FileIO.write returns byte count")
            raw.seek(0)
            ok(raw.read(3) == b"raw", "FileIO.read returns raw bytes")
            ok(raw.tell() == 3, "FileIO.tell tracks the position")
            raw.seek(0, os.SEEK_END)
            ok(raw.tell() == 16, "FileIO seek to end reports the length")
            ok(not raw.closed, "FileIO stays open until close()")
        finally:
            raw.close()
        ok(raw.closed, "FileIO.close marks the object closed")
        try:
            raw.read(1)
            ok(False, "read after close raises ValueError")
        except ValueError:
            ok(True, "read after close raises ValueError")


def check_buffered():
    with tempfile.TemporaryFile() as tmp:
        with io.BufferedWriter(io.FileIO(os.dup(tmp.fileno()), "w+")) as bw:
            bw.write(b"buffered-bytes")
            bw.flush()
            ok(not bw.closed, "BufferedWriter alive until context exit")
        # The dup'd descriptors share one file offset with tmp; rewind the
        # shared description before opening readers.
        tmp.seek(0)
        with io.BufferedReader(io.FileIO(os.dup(tmp.fileno()), "r")) as br:
            ok(br.read(6) == b"buffer", "BufferedReader serves buffered reads")
            ok(br.read() == b"ed-bytes", "BufferedReader drains the rest")

        tmp.seek(0)
        with io.BufferedRandom(io.FileIO(os.dup(tmp.fileno()), "w+")) as ba:
            ba.write(b"0123456789")
            ba.flush()
            ba.seek(4)
            ok(ba.read(3) == b"456", "BufferedRandom seeks precisely")
            ba.seek(5)
            ba.write(b"XY")
            ba.seek(4)
            ok(ba.read(3) == b"4XY", "BufferedRandom overwrite at offset")


def check_text_io():
    with tempfile.TemporaryFile() as tmp:
        fd = os.dup(tmp.fileno())
        with io.TextIOWrapper(io.FileIO(fd, "w+"), encoding="utf-8") as tw:
            tw.write("line1\nline2\n")
            tw.flush()
        tmp.seek(0)
        with io.TextIOWrapper(io.FileIO(os.dup(tmp.fileno()), "r"),
                              encoding="utf-8") as tr:
            lines = tr.readlines()
            ok(lines == ["line1\n", "line2\n"],
               "TextIOWrapper splits lines on newline")

        tmp.seek(0)
        # FileIO on an existing descriptor never applies O_TRUNC, so the
        # previous contents must be removed explicitly.
        tmp.truncate(0)
        with io.TextIOWrapper(io.FileIO(os.dup(tmp.fileno()), "w+"),
                              encoding="utf-8",
                              newline="") as tn:
            tn.write("a\r\nb\n")
            tn.flush()
        tmp.seek(0)
        with io.TextIOWrapper(io.FileIO(os.dup(tmp.fileno()), "r"),
                              encoding="utf-8", newline="") as tn2:
            ok(tn2.read() == "a\r\nb\n",
               "newline='' preserves original line endings")


def check_bytesio():
    bio = io.BytesIO()
    bio.write(b"memory-stream")
    ok(bio.getvalue() == b"memory-stream", "BytesIO getvalue roundtrip")
    bio.seek(0)
    ok(bio.read(6) == b"memory", "BytesIO seek/read")
    ok(bio.seek(0, os.SEEK_END) == 13, "BytesIO end position is the length")
    bio.truncate(4)
    ok(bio.getvalue() == b"memo", "BytesIO truncate shrinks content")
    bio.close()
    try:
        bio.write(b"x")
        ok(False, "write after close raises ValueError")
    except ValueError:
        ok(True, "write after close raises ValueError")


def check_closed_flags():
    with tempfile.TemporaryFile() as tmp:
        raw = io.FileIO(os.dup(tmp.fileno()), "r")
        ok(raw.readable() and raw.writable() is False,
           "FileIO r+w capability flags")
        raw.close()
        try:
            raw.readable()
            ok(False, "closed FileIO rejects queries")
        except ValueError:
            ok(True, "closed FileIO rejects queries")


def main():
    check_fileio_raw()
    check_buffered()
    check_text_io()
    check_bytesio()
    check_closed_flags()

    if FAILS:
        print("T44: %d FAILED" % len(FAILS))
        return 1
    print("T44_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
