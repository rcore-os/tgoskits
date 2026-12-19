#!/usr/bin/env python3
"""t45: shutil module basics (Python3.12 stdlib, kernel-facing).

Covers file copy/copyfileobj, directory copytree/rmtree, atomic-ish move
via os.rename, disk_usage (statvfs) and which() lookup. Uses only the
standard library and a private temp directory, so it is safe to run both
on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import shutil
import sys
import tempfile

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_copy_file():
    with tempfile.TemporaryDirectory(prefix="t51_") as base:
        src = os.path.join(base, "src.txt")
        dst = os.path.join(base, "dst.txt")
        with open(src, "wb") as f:
            f.write(b"copy-payload" * 10)

        shutil.copyfile(src, dst)
        with open(dst, "rb") as f:
            ok(f.read() == b"copy-payload" * 10,
               "copyfile reproduces the content byte for byte")

        shutil.copy(src, os.path.join(base, "copied.txt"))
        ok(os.path.exists(os.path.join(base, "copied.txt")),
           "copy creates the destination file")

        with open(src, "rb") as fsrc, \
                open(os.path.join(base, "obj.txt"), "wb") as fdst:
            shutil.copyfileobj(fsrc, fdst, length=16)
        with open(os.path.join(base, "obj.txt"), "rb") as f:
            ok(f.read() == b"copy-payload" * 10,
               "copyfileobj streams in chunks without loss")

        if hasattr(os, "chmod"):
            os.chmod(src, 0o640)
            mode = os.stat(src).st_mode & 0o777
            ok(mode == 0o640, "chmod applied the requested mode")


def check_tree_ops():
    with tempfile.TemporaryDirectory(prefix="t51_") as base:
        tree = os.path.join(base, "tree")
        os.makedirs(os.path.join(tree, "sub", "deep"))
        for rel in ("a.txt", "sub/b.txt", "sub/deep/c.txt"):
            with open(os.path.join(tree, rel), "w") as f:
                f.write(rel)

        shutil.copytree(tree, os.path.join(base, "copy"))
        found = []
        for root, _dirs, files in os.walk(os.path.join(base, "copy")):
            found.extend(files)
        ok(sorted(found) == ["a.txt", "b.txt", "c.txt"],
           "copytree replicated every file")

        shutil.rmtree(os.path.join(base, "copy"))
        ok(not os.path.exists(os.path.join(base, "copy")),
           "rmtree removed the whole tree")


def check_move_and_replace():
    with tempfile.TemporaryDirectory(prefix="t51_") as base:
        a = os.path.join(base, "a.bin")
        b = os.path.join(base, "b.bin")
        with open(a, "wb") as f:
            f.write(b"AAAA")
        with open(b, "wb") as f:
            f.write(b"BBBB")

        shutil.move(a, b)
        with open(b, "rb") as f:
            ok(f.read() == b"AAAA", "move overwrote the destination")
        ok(not os.path.exists(a), "move removed the source")

        c = os.path.join(base, "c.bin")
        shutil.move(b, c)
        ok(os.path.exists(c) and not os.path.exists(b),
           "move relocates to a fresh path")


def check_disk_usage():
    with tempfile.TemporaryDirectory(prefix="t51_") as base:
        usage = shutil.disk_usage(base)
        ok(usage.total > 0, "disk_usage reports a positive total")
        ok(usage.used <= usage.total, "used does not exceed total")
        ok(usage.free >= 0, "free is non-negative")
        ok(usage.free + usage.used <= usage.total + usage.free,
           "accounting stays self-consistent")


def check_which():
    with tempfile.TemporaryDirectory(prefix="t51_") as base:
        prog = os.path.join(base, "mytool")
        with open(prog, "w") as f:
            f.write("#!/bin/sh\nexit 0\n")
        os.chmod(prog, 0o755)

        old_path = os.environ.get("PATH", "")
        os.environ["PATH"] = base
        try:
            found = shutil.which("mytool")
            ok(found is not None and os.path.samefile(found, prog),
               "which locates an executable on PATH")
            ok(shutil.which("definitely-missing-tool") is None,
               "which returns None for absent programs")
        finally:
            os.environ["PATH"] = old_path


def check_unpack_archive_helpers():
    # Lightweight sanity: make_archive/unpack_archive roundtrip a zip.
    import zipfile
    with tempfile.TemporaryDirectory(prefix="t51_") as base:
        src_dir = os.path.join(base, "src")
        os.makedirs(src_dir)
        with open(os.path.join(src_dir, "f.txt"), "w") as f:
            f.write("zip-content")

        archive = shutil.make_archive(os.path.join(base, "arc"), "zip",
                                      src_dir)
        ok(os.path.exists(archive), "make_archive produced the zip")

        out_dir = os.path.join(base, "out")
        shutil.unpack_archive(archive, out_dir)
        ok(os.path.exists(os.path.join(out_dir, "f.txt")),
           "unpack_archive restored the files")


def main():
    check_copy_file()
    check_tree_ops()
    check_move_and_replace()
    check_disk_usage()
    check_which()
    check_unpack_archive_helpers()

    if FAILS:
        print("T45: %d FAILED" % len(FAILS))
        return 1
    print("T45_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
