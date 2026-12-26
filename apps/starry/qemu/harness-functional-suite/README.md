# Harness Functional Suite

This is an independent Linux/StarryOS harness-facing test suite. It uses
protocol-level mock adapters for DSH, Codex CLI, and Claude Code; it does not
require an external account, model service, or network access.

The same Python suite runs on the host Linux and inside StarryOS x86_64 QEMU.
For each mock adapter it checks file writes, file reads, shell execution, file
search, and failure propagation through a real subprocess boundary.

## Run on Linux

```bash
python3 apps/starry/qemu/harness-functional-suite/python/test_harness_suite.py
```

Expected result:

```text
HARNESS_SUITE_RESULT PASS=18 FAIL=0 TOTAL=18
HARNESS_FUNCTIONAL_SUITE_PASSED
```

## Run on StarryOS x86_64 QEMU

```bash
cargo xtask starry app qemu -t qemu/harness-functional-suite --arch x86_64
```

Expected result:

```text
HARNESS_SUITE_RESULT PASS=18 FAIL=0 TOTAL=18
HARNESS_FUNCTIONAL_SUITE_PASSED
```

The suite is independent of `apps/starry/harness-suite` / PR #3414. The
existing suite is reference only; this app has its own runner and mock
protocol implementation.
