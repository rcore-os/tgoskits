#!/usr/bin/env python3
"""t34: os + pathlib filesystem basics (Python3.12 stdlib, kernel-facing).

Covers directory/file creation, listing, rename, removal, stat, cwd handling,
pathlib Path operations, text/binary IO modes and tempfile helpers. Uses only
the standard library and a private temp directory, so it is safe to run both
on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import shutil
import stat
import sys
import tempfile
from pathlib import Path

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_os_module(base):
    # directories
    nested = os.path.join(base, "a", "b", "c")
    os.makedirs(nested)
    ok(os.path.isdir(nested), "os.makedirs nested directories")

    entries = sorted(os.listdir(base))
    ok(entries == ["a"], "os.listdir sees created entry")

    # files
    f1 = os.path.join(base, "one.txt")
    with open(f1, "w", encoding="utf-8") as fh:
        fh.write("hello starry")
    ok(os.path.isfile(f1), "os.path.isfile on new file")
    ok(os.path.getsize(f1) == 12, "os.path.getsize matches write length")

    f2 = os.path.join(base, "two.txt")
    os.rename(f1, f2)
    ok(not os.path.exists(f1) and os.path.exists(f2), "os.rename moves file")

    with open(f2, "a", encoding="utf-8") as fh:
        fh.write("!")
    with open(f2, "r", encoding="utf-8") as fh:
        data = fh.read()
    ok(data == "hello starry!", "append + read roundtrip")

    # scandir / stat
    names = [e.name for e in os.scandir(base)]
    ok(sorted(names) == ["a", "two.txt"], "os.scandir enumerates entries")
    st = os.stat(f2)
    ok(st.st_size == 13 and stat.S_ISREG(st.st_mode), "os.stat size + regular file")

    # path helpers
    ok(os.path.basename(f2) == "two.txt", "os.path.basename")
    ok(os.path.dirname(f2) == base, "os.path.dirname")
    ok(os.path.isabs(base), "os.path.isabs")
    ok(os.path.join("x", "y") == os.path.join("x", "y"), "os.path.join stable")

    # cwd
    old = os.getcwd()
    os.chdir(base)
    ok(os.getcwd() == base, "os.chdir + getcwd")
    os.chdir(old)

    # remove
    os.remove(f2)
    ok(not os.path.exists(f2), "os.remove deletes file")
    shutil.rmtree(os.path.join(base, "a"))
    ok(not os.path.exists(os.path.join(base, "a")), "shutil.rmtree removes tree")


def check_pathlib(base):
    root = Path(base) / "pl"
    root.mkdir()
    ok(root.is_dir(), "Path.mkdir + is_dir")

    target = root / "data.bin"
    target.write_bytes(b"\x00\x01\x02" * 10)
    ok(target.exists() and target.is_file(), "Path.write_bytes + exists/is_file")
    ok(target.stat().st_size == 30, "Path.stat().st_size")

    target.write_text("unicode-文本", encoding="utf-8")
    ok(target.read_text(encoding="utf-8") == "unicode-文本",
       "Path.write_text/read_text with utf-8")

    (root / "sub").mkdir()
    (root / "sub" / "inner.txt").write_text("x")
    count = sum(1 for _ in root.rglob("*"))
    ok(count == 3, "Path.rglob counts tree entries")

    ok(target.name == "data.bin", "Path.name")
    ok(target.suffix == ".bin", "Path.suffix")
    ok(target.parent == root, "Path.parent")
    ok(target.with_suffix(".txt").name == "data.txt", "Path.with_suffix")
    ok(target.is_relative_to(root), "Path.is_relative_to")

    renamed = root / "renamed.txt"
    target.rename(renamed)
    ok(renamed.exists() and not target.exists(), "Path.rename")

    renamed.unlink()
    ok(not renamed.exists(), "Path.unlink")

    ok(str(root / "x").endswith("/x") or str(root / "x").endswith("\\x"),
       "Path join string form")

    shutil.rmtree(root)
    ok(not root.exists(), "cleanup removes pathlib tree")


def check_tempfile_and_io(base):
    d = tempfile.mkdtemp(dir=base)
    ok(os.path.isdir(d), "tempfile.mkdtemp")
    shutil.rmtree(d)

    with tempfile.NamedTemporaryFile(dir=base, delete=False) as tf:
        tf.write(b"bin-data")
        tmp_name = tf.name
    with open(tmp_name, "rb") as fh:
        ok(fh.read() == b"bin-data", "NamedTemporaryFile binary roundtrip")
    os.remove(tmp_name)

    # open() modes
    p = os.path.join(base, "modes.txt")
    with open(p, "w", encoding="utf-8") as fh:
        fh.write("line1\nline2\n")
    with open(p, "r", encoding="utf-8", newline="") as fh:
        raw = fh.read()
    ok(raw == "line1\nline2\n", "text mode preserves newlines")
    with open(p, "rb") as fh:
        ok(fh.read() == b"line1\nline2\n", "binary mode readback")
    os.remove(p)


def main():
    base = tempfile.mkdtemp(prefix="t40_")
    try:
        check_os_module(base)
        check_pathlib(base)
        check_tempfile_and_io(base)
    finally:
        shutil.rmtree(base, ignore_errors=True)

    if FAILS:
        print("T34: %d FAILED" % len(FAILS))
        return 1
    print("T34_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
