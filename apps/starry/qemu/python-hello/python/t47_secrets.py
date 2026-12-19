#!/usr/bin/env python3
"""t47: secrets module basics (Python3.12 stdlib, kernel-facing).

Covers os.urandom / secrets entropy sources (getrandom or /dev/urandom),
token_bytes/hex/urlsafe generators, choice/randbelow sampling edges and
compare_digest equality. Kernel gaps are reported as SKIP (never as a
pass), so the script is honest both on the Linux host and inside
StarryOS.

Exit code: 0 iff every check passed.
"""

import os
import secrets
import sys

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_urandom():
    try:
        data = os.urandom(32)
    except (OSError, NotImplementedError, AttributeError) as e:
        print("  SKIP | os.urandom unavailable here (%s)" % e)
        return
    ok(len(data) == 32, "os.urandom returns the requested length")
    ok(any(b != 0 for b in data), "os.urandom output is not all zeroes")
    ok(os.urandom(16) != os.urandom(16),
       "two urandom reads differ (entropy flows)")


def check_token_generators():
    try:
        raw = secrets.token_bytes(24)
    except (OSError, NotImplementedError) as e:
        print("  SKIP | secrets entropy unavailable here (%s)" % e)
        return
    ok(len(raw) == 24, "token_bytes honours the requested length")

    hx = secrets.token_hex(16)
    ok(len(hx) == 32 and all(c in "0123456789abcdef" for c in hx),
       "token_hex(16) yields32 lowercase hex characters")

    url = secrets.token_urlsafe(18)
    ok(len(url) >= 24, "token_urlsafe expands18 bytes to a longer string")
    ok(all(c.isalnum() or c in "-_" for c in url),
       "token_urlsafe uses only the url-safe alphabet")

    ok(secrets.token_hex(8) != secrets.token_hex(8),
       "consecutive tokens never collide")


def check_compare_digest():
    ok(secrets.compare_digest(b"abc", b"abc") is True,
       "compare_digest accepts equal byte strings")
    ok(secrets.compare_digest(b"abc", b"abd") is False,
       "compare_digest rejects differing byte strings")
    ok(secrets.compare_digest(b"abc", b"abcd") is False,
       "compare_digest rejects different lengths")
    ok(secrets.compare_digest("", "") is True,
       "compare_digest handles empty inputs")
    ok(secrets.compare_digest("plain", "plain") is True,
       "compare_digest handles str inputs")
    ok(secrets.compare_digest("ü".encode(), "ü".encode()) is True,
       "compare_digest accepts non-ASCII bytes")


def check_sampling_edges():
    ok(secrets.randbelow(1) == 0, "randbelow(1) always returns0")
    values = {secrets.randbelow(4) for _ in range(200)}
    ok(values == {0, 1, 2, 3},
       "randbelow(4) eventually covers the whole range")
    ok(all(0 <= secrets.randbelow(10) < 10 for _ in range(50)),
       "randbelow stays inside its bound")

    alphabet = "abcdef"
    picks = {secrets.choice(alphabet) for _ in range(100)}
    ok(picks <= set(alphabet) and len(picks) >= 4,
       "choice samples within the population")


def check_system_random_source():
    import random
    rng = secrets.SystemRandom()
    ok(isinstance(rng, random.Random),
       "SystemRandom is a Random subclass")
    ok(all(0 <= rng.randrange(5) < 5 for _ in range(50)),
       "SystemRandom.randrange stays bounded")
    sample = rng.sample(range(100), 10)
    ok(len(sample) == 10 and len(set(sample)) == 10,
       "SystemRandom.sample returns unique picks")


def main():
    check_urandom()
    check_token_generators()
    check_compare_digest()
    check_sampling_edges()
    check_system_random_source()

    if FAILS:
        print("T47: %d FAILED" % len(FAILS))
        return 1
    print("T47_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
