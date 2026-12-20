#!/usr/bin/env python3
"""Run all registered Python smoke tests in the guest or on Linux."""

import os
import sys
import unittest


MODULES = (
    "t37_select",
    "t38_mmap",
    "t39_resource",
    "t40_fcntl",
    "t41_socket",
    "t50_pwd_grp",
)

SKIPPED = 0


def main():
    pid = os.getpid()
    cwd = os.getcwd()
    print(f"Hello from Python {sys.version}!")
    print(f"PID: {pid}")
    print(f"CWD: {cwd}")
    print(f"Platform: {sys.platform}")
    if not isinstance(pid, int) or pid <= 0 or not cwd:
        print("Invalid PID or working directory")
        return False

    passed = 0
    skipped = 0
    failed = 0
    total = 0
    for name in MODULES:
        suite = unittest.defaultTestLoader.loadTestsFromName(name)
        result = unittest.TestResult()
        suite.run(result)
        total += result.testsRun
        if result.testsRun > 0 and result.wasSuccessful():
            if result.skipped:
                skipped += 1
                status = "SKIP"
            else:
                passed += 1
                status = "PASS"
        else:
            failed += 1
            status = "FAIL"
        print(f"[{status}] {name} ({result.testsRun} tests)", flush=True)
        for test, details in result.failures + result.errors + result.skipped:
            print(test, details)

    print(f"PYTHON-HELLO: {passed}/{len(MODULES)} modules passed, "
          f"{skipped} skipped, {total} tests")
    global SKIPPED
    SKIPPED = skipped
    return total > 0 and failed == 0


if __name__ == "__main__":
    success = main()
    if success and SKIPPED:
        print(f"TEST PASSED ({SKIPPED} module skipped)")
    else:
        print("TEST PASSED" if success else "TEST FAILED")
    sys.exit(0 if success else 1)
