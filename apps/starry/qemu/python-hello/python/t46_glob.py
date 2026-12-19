#!/usr/bin/env python3
"""t46: glob module basics (Python3.12 stdlib, kernel-facing).

Covers wildcard matching over directories (via scandir), recursive ** walks,
character classes, filtering with iglob and os.path interplay. Uses only
the standard library and a private temp directory, so it is safe to run
both on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import glob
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


def build_tree(base):
    for rel in ("a.txt", "b.txt", "c.log", "sub/d.txt", "sub/e.log",
                "sub/deep/f.txt"):
        path = os.path.join(base, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(rel)


def check_wildcards(base):
    txt = sorted(glob.glob(os.path.join(base, "*.txt")))
    ok([os.path.basename(p) for p in txt] == ["a.txt", "b.txt"],
       "glob '*.txt' matches top-level text files only")

    log = glob.glob(os.path.join(base, "*.log"))
    ok([os.path.basename(p) for p in log] == ["c.log"],
       "glob '*.log' matches only log files")

    all_files = glob.glob(os.path.join(base, "*"))
    ok(len(all_files) == 4,
       "glob '*' lists files plus the subdirectory")


def check_classes_and_question(base):
    ok(glob.glob(os.path.join(base, "??.txt")) == [],
       "glob '??.txt' skips single-character names")

    two = os.path.join(base, "xy.txt")
    with open(two, "w") as f:
        f.write("x")
    try:
        q = sorted(glob.glob(os.path.join(base, "??.txt")))
        ok([os.path.basename(p) for p in q] == ["xy.txt"],
           "glob '??.txt' matches exactly two-character names")
    finally:
        os.remove(two)

    cls = sorted(glob.glob(os.path.join(base, "[ab].txt")))
    ok([os.path.basename(p) for p in cls] == ["a.txt", "b.txt"],
       "glob character class [ab] matches")


def check_recursive(base):
    deep = glob.glob(os.path.join(base, "**", "f.txt"), recursive=True)
    ok(len(deep) == 1 and os.path.basename(deep[0]) == "f.txt",
       "recursive '**' reaches nested files")

    all_txt = glob.glob(os.path.join(base, "**", "*.txt"), recursive=True)
    ok(len(all_txt) == 4,
       "recursive '**/*.txt' finds every text file in the tree")


def check_iglob_and_filter(base):
    seen = sorted(os.path.basename(p)
                  for p in glob.iglob(os.path.join(base, "*.txt")))
    ok(seen == ["a.txt", "b.txt"], "iglob iterates the same matches")

    filtered = glob.glob(os.path.join(base, "*.txt"),
                         include_hidden=True)
    ok(len(filtered) == 2, "glob accepts the include_hidden kwarg")

    no_dir = [p for p in glob.glob(os.path.join(base, "*"))
              if os.path.isfile(p)]
    ok(len(no_dir) == 3,
       "glob results combine cleanly with os.path.isfile")


def check_nonexistent(base):
    ok(glob.glob(os.path.join(base, "*.nope")) == [],
       "glob returns an empty list when nothing matches")
    ok(glob.glob(os.path.join(base, "missing_dir", "*")) == [],
       "glob on a missing directory returns empty")


def main():
    with tempfile.TemporaryDirectory(prefix="t52_") as base:
        build_tree(base)
        check_wildcards(base)
        check_classes_and_question(base)
        check_recursive(base)
        check_iglob_and_filter(base)
        check_nonexistent(base)

    if FAILS:
        print("T46: %d FAILED" % len(FAILS))
        return 1
    print("T46_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
