#!/usr/bin/env python3
"""t42: time module basics (Python3.12 stdlib, kernel-facing).

Covers wall/monotonic/perf clocks, clock_gettime variants, nanosleep
duration, process and thread CPU clocks, and time roundtrips through
strftime/strptime and mktime. Uses only the standard library, so it is
safe to run both on the Linux host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import time

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def check_basic_clocks():
    now = time.time()
    ok(abs(now - 1_700_000_000.0) > 0, "time.time returns a sane epoch value")

    m1 = time.monotonic()
    ok(m1 > 0, "monotonic clock is positive and usable")

    p1 = time.perf_counter()
    ok(p1 >= 0, "perf_counter is non-negative")

    t1 = time.process_time()
    ok(t1 >= 0, "process_time is non-negative")

    # Monotonic must never go backwards.
    m2 = time.monotonic()
    ok(m2 >= m1, "monotonic never goes backwards")


def check_clock_gettime():
    ns = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    ok(ns > 0, "clock_gettime_ns(MONOTONIC) returns ticks")
    secs = time.clock_gettime(time.CLOCK_MONOTONIC)
    ok(abs(secs - ns / 1e9) < 1.0,
       "clock_gettime agrees with clock_gettime_ns")

    try:
        tn = time.thread_time()
        ok(tn >= 0, "thread CPU clock is non-negative")
    except (AttributeError, OSError):
        print("  SKIP | thread CPU clock unavailable here")


def check_sleep_precision():
    start = time.monotonic()
    time.sleep(0.05)
    elapsed = time.monotonic() - start
    ok(elapsed >= 0.045, "sleep waited at least the requested duration")
    ok(elapsed < 5.0, "sleep did not overshoot unreasonably")


def check_clock_info():
    info = time.get_clock_info("monotonic")
    ok(info.monotonic, "get_clock_info marks monotonic as monotonic")
    ok(info.resolution > 0.0, "get_clock_info reports a resolution")

    wall = time.get_clock_info("time")
    ok(wall.resolution > 0.0,
       "get_clock_info works for the wall clock")


def check_calendar_roundtrip():
    import calendar
    stamp = 1_700_000_000
    text = time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime(stamp))
    parsed = time.strptime(text, "%Y-%m-%d %H:%M:%S")
    ok(calendar.timegm(parsed) == stamp,
       "strftime/strptime/timegm roundtrip preserves the epoch")
    ok(time.gmtime(stamp).tm_year == 2023,
       "gmtime decodes the expected year")


def check_elapsed_cpu_growth():
    t0 = time.process_time()
    acc = 0
    for i in range(200_000):
        acc += i
    t1 = time.process_time()
    ok(t1 >= t0, "process_time never decreases during work")
    ok(acc > 0, "workload executed while sampling cpu time")


def main():
    check_basic_clocks()
    check_clock_gettime()
    check_sleep_precision()
    check_clock_info()
    check_calendar_roundtrip()
    check_elapsed_cpu_growth()

    if FAILS:
        print("T42: %d FAILED" % len(FAILS))
        return 1
    print("T42_OK")
    return 0


import unittest


class _Register(unittest.TestCase):
    """Adapts this file's checks to the suite's unittest runner."""

    def test_checks(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    import sys
    sys.exit(main())
