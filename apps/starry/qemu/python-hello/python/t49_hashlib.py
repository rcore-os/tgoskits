#!/usr/bin/env python3
"""t49: hashlib module basics (Python3.12 stdlib).

Covers md5/sha1/sha256/sha512 known test vectors, hexdigest/digest
consistency, streaming updates, blake2b/blake2s, shake extendable
outputs, compare_digest-style equality and copy() of hash objects.
Pure standard library, so it is safe to run both on the Linux host and
inside StarryOS (OpenSSL or the pure-Python fallback both qualify).

Exit code: 0 iff every check passed.
"""

import hashlib
import sys

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_sha256_vectors():
    empty = hashlib.sha256(b"").hexdigest()
    ok(empty ==
       "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
       "sha256 of the empty string matches the known vector")

    abc = hashlib.sha256(b"abc").hexdigest()
    ok(abc ==
       "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
       "sha256 of 'abc' matches the known vector")

    two_block = hashlib.sha256(
        b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").hexdigest()
    ok(two_block ==
       "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
       "sha256 of the two-block vector matches")


def check_md5_sha1():
    ok(hashlib.md5(b"").hexdigest() ==
       "d41d8cd98f00b204e9800998ecf8427e", "md5 empty vector")
    ok(hashlib.md5(b"abc").hexdigest() ==
       "900150983cd24fb0d6963f7d28e17f72", "md5 'abc' vector")
    ok(hashlib.sha1(b"abc").hexdigest() ==
       "a9993e364706816aba3e25717850c26c9cd0d89d", "sha1 'abc' vector")


def check_digest_consistency():
    data = b"consistency-check"
    h = hashlib.sha256(data)
    ok(h.digest() == bytes.fromhex(h.hexdigest()),
       "digest and hexdigest agree")
    ok(len(h.digest()) == 32, "sha256 digest is32 bytes")
    ok(len(hashlib.sha512(data).digest()) == 64, "sha512 digest is64 bytes")
    ok(hashlib.sha256(data).copy().hexdigest() == h.hexdigest(),
       "hash objects can be copied mid-stream")


def check_streaming_updates():
    h = hashlib.sha256()
    h.update(b"hello ")
    h.update(b"world")
    ok(h.hexdigest() == hashlib.sha256(b"hello world").hexdigest(),
       "incremental updates equal one-shot hashing")

    h2 = hashlib.sha256(b"hello ")
    h2.update(b"world")
    ok(h2.hexdigest() == h.hexdigest(),
       "constructor seed plus update matches pure updates")


def check_blake2_and_shake():
    ok(hashlib.blake2b(b"x").hexdigest() ==
       hashlib.blake2b(b"x").hexdigest(),
       "blake2b is deterministic")
    ok(len(hashlib.blake2b(b"x").digest()) == 64,
       "blake2b default size is64 bytes")
    ok(len(hashlib.blake2s(b"x").digest()) == 32,
       "blake2s default size is32 bytes")

    shake = hashlib.shake_128(b"y")
    ok(len(shake.digest(16)) == 16, "shake_128 digest(16) is16 bytes")
    ok(len(shake.digest(64)) == 64, "shake_128 digest(64) is64 bytes")
    ok(shake.digest(16) == hashlib.shake_128(b"y").digest(16),
       "shake output is deterministic per length")


def check_algorithms_available():
    names = set(hashlib.algorithms_available)
    for algo in ("md5", "sha1", "sha256", "sha512"):
        ok(algo in names, "%s is available" % algo)
    ok(len(names) >= 4, "several algorithms are registered")


def check_file_style_usage():
    class Sink:
        def __init__(self):
            self.total = 0

        def update(self, chunk):
            self.total += len(chunk)

        def hexdigest(self):
            return "%016x" % self.total

    # hashlib supports arbitrary buffer objects via from_python-style
    # update; emulate a streaming file read in chunks.
    h = hashlib.sha256()
    payload = b"chunked-payload" * 100
    for i in range(0, len(payload), 64):
        h.update(payload[i:i + 64])
    ok(h.hexdigest() == hashlib.sha256(payload).hexdigest(),
       "chunked feeding matches the whole-buffer hash")
    s = Sink()
    ok(s.total == 0, "sink starts empty")
    s.update(payload)
    ok(s.total == len(payload), "sink accumulates every byte")


def main():
    check_sha256_vectors()
    check_md5_sha1()
    check_digest_consistency()
    check_streaming_updates()
    check_blake2_and_shake()
    check_algorithms_available()
    check_file_style_usage()

    if FAILS:
        print("T49: %d FAILED" % len(FAILS))
        return 1
    print("T49_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
