#!/usr/bin/python3
"""Retry a transient AxVisor dependency install without replaying the test."""

from contextlib import contextmanager
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time


@contextmanager
def npm_path():
    # axbuild starts npm directly. A shell function would only cover host checks.
    original = os.environ["PATH"]
    with tempfile.TemporaryDirectory(prefix="jenkins-npm-") as directory:
        wrapper = Path(directory) / "npm"
        shutil.copyfile(__file__, wrapper)
        wrapper.chmod(0o700)
        os.environ["PATH"] = directory + os.pathsep + original
        try:
            yield
        finally:
            os.environ["PATH"] = original


def main():
    directory = str(Path(__file__).parent)
    os.environ["PATH"] = os.pathsep.join(p for p in os.get_exec_path() if p != directory)
    command = ["npm", *sys.argv[1:]]
    if sys.argv[1:2] != ["ci"]:
        os.execvp("npm", command)

    # A reset while reading a tarball can happen after npm's HTTP retries.
    # Keep recovered errors out of diagnostics for later failures in this check.
    with tempfile.TemporaryFile() as errors:
        status = subprocess.call(command, stderr=errors)
        errors.seek(0)
        code = next((m[1] for line in errors if (m := re.fullmatch(
            rb"npm error code (ECONNRESET|ETIMEDOUT|EAI_AGAIN|ESOCKETTIMEDOUT)\s*", line))), None)
        if status <= 0 or not code:
            errors.seek(0)
            shutil.copyfileobj(errors, sys.stderr.buffer)
            return status if status >= 0 else 128 - status
    print(f"WARNING: npm ci interrupted ({code.decode()}), retrying once", file=sys.stderr)
    time.sleep(1)
    os.execvp("npm", command)


if __name__ == "__main__":
    sys.exit(main())
