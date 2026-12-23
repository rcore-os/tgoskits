#!/usr/bin/env python3
"""Exercise the real board init script with a transfer that leaves partial data."""

from __future__ import annotations

import os
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

FILES = (
    "runtime.tar.gz.part-0",
    "runtime.tar.gz.part-1",
    "linux-perf-run",
    "linux-perf-workload",
)

FAKE_CURL = """#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-o" ]; then shift; output=$1; fi
  shift
done
printf "%s\\n" "#!/bin/sh" "echo STARRY_LINUX_PERF_PASSED" > "$output"
if [ "${TRANSFER_RETRY_ONCE:-0}" = 1 ]; then
  if [ -e "$output.attempted" ]; then exit 0; fi
  touch "$output.attempted"
fi
exit 18
"""


def main() -> int:
    app_dir = Path(__file__).resolve().parent
    with tempfile.TemporaryDirectory(prefix="linux-perf-download-") as tmp:
        root = Path(tmp)
        bin_dir = root / "bin"
        tmp_dir = root / "tmp"
        bin_dir.mkdir()
        tmp_dir.mkdir()

        for name, content in (("curl", FAKE_CURL), ("sleep", "#!/bin/sh\nexit 0\n")):
            script = bin_dir / name
            script.write_text(content)
            script.chmod(script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        base_env = {
            **os.environ,
            "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
            "TMPDIR": str(tmp_dir),
            "STARRY_LINUX_PERF_ARCHIVE_0_URL": "fixture://archive0",
            "STARRY_LINUX_PERF_ARCHIVE_1_URL": "fixture://archive1",
            "STARRY_LINUX_PERF_RUNNER_URL": "fixture://runner",
            "STARRY_LINUX_PERF_WORKLOAD_URL": "fixture://workload",
        }

        failed = subprocess.run(
            ["sh", str(app_dir / "init.sh")],
            env=base_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        lines = failed.stdout.splitlines()
        if "STARRY_LINUX_PERF_PASSED" in lines:
            raise AssertionError("board init executed an incomplete download")
        if "STARRY_LINUX_PERF_FAILED: session assets" not in lines:
            raise AssertionError(f"missing failure marker in output:\n{failed.stdout}")
        session_dir = tmp_dir / "starry-linux-perf-session"
        for name in FILES:
            if (session_dir / name).exists():
                raise AssertionError(f"incomplete transfer published {name}")

        recovered = subprocess.run(
            ["sh", str(app_dir / "init.sh")],
            env={**base_env, "TRANSFER_RETRY_ONCE": "1"},
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=True,
        )
        if "STARRY_LINUX_PERF_PASSED" not in recovered.stdout.splitlines():
            raise AssertionError(f"missing pass marker in recovered output:\n{recovered.stdout}")
        for name in FILES:
            artifact = session_dir / name
            if not artifact.is_file() or artifact.stat().st_size == 0:
                raise AssertionError(f"missing recovered session file {name}")
            if not (session_dir / f"{name}.part.attempted").exists():
                raise AssertionError(f"expected retry marker for {name}")

    print("LINUX_PERF_DOWNLOAD_TEST_OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
