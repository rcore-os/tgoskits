#!/usr/bin/env python3
"""Run all registered Python smoke tests in the guest or on Linux."""

import os
import sys
import unittest


MODULES = (
    "t01_math",
    "t02_decimal",
    "t03_fractions",
    "t04_statistics",
    "t05_string",
    "t06_re",
    "t07_textwrap",
    "t08_difflib",
    "t09_collections",
    "t10_heapq",
    "t11_bisect",
    "t12_array",
    "t13_json",
    "t14_csv",
    "t15_pickle",
    "t16_base64",
    "t17_binascii",
    "t18_codecs",
    "t19_struct",
    "t20_itertools",
    "t21_functools",
    "t22_operator",
    "t23_dataclasses",
    "t24_enum",
    "t25_copy",
    "t26_types",
    "t27_graphlib",
    "t28_random",
    "t29_configparser",
    "t30_tomllib",
    "t31_shlex",
    "t32_html",
    "t33_urllib_parse",
    "t34_os_pathlib",
    "t35_signal",
    "t36_subprocess",
    "t37_select",
    "t38_mmap",
    "t39_resource",
    "t40_fcntl",
    "t41_socket",
    "t42_time",
    "t43_threading",
    "t44_io",
    "t45_shutil",
    "t46_glob",
    "t47_secrets",
    "t48_errno",
    "t49_hashlib",
    "t50_pwd_grp",
    "t51_gc",
    "t52_weakref",
)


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
    total = 0
    for name in MODULES:
        suite = unittest.defaultTestLoader.loadTestsFromName(name)
        result = unittest.TestResult()
        suite.run(result)
        total += result.testsRun
        ok = result.testsRun > 0 and result.wasSuccessful() and not result.skipped
        if ok:
            passed += 1
        status = "PASS" if ok else "FAIL"
        print(f"[{status}] {name} ({result.testsRun} tests)", flush=True)
        for test, details in result.failures + result.errors + result.skipped:
            print(test, details)

    print(f"PYTHON-HELLO: {passed}/{len(MODULES)} modules passed, {total} tests")
    return total > 0 and passed == len(MODULES)


if __name__ == "__main__":
    success = main()
    print("TEST PASSED" if success else "TEST FAILED")
    sys.exit(0 if success else 1)
