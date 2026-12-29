"""Regression for tools/run-all.sh from a clean cargo target.

The runner package ships two binaries (`harness-suite` and the `fake-agent`
sidecar). `cargo run --bin harness-suite` only builds the first, so a clean
target must be built up front or every dimension fails to spawn the sidecar.
"""

import json
import os
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "target" / "harness-suite"


class RunAllFromEmptyTargetTest(unittest.TestCase):
    def test_clean_target_builds_fake_agent_and_passes(self):
        target = tempfile.mkdtemp(prefix="harness-suite-runall-")
        self.assertTrue(
            not os.listdir(target), "cargo target must start empty for this regression"
        )
        env = dict(os.environ, CARGO_TARGET_DIR=target)
        result = subprocess.run(
            ["bash", str(ROOT / "tools" / "run-all.sh"), "fake"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=600,
        )
        try:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("run-all: all agents passed", result.stdout)
            matrix_path = OUT_DIR / "host-matrix.json"
            self.assertTrue(matrix_path.is_file(), "matrix must be written")
            matrix = json.loads(matrix_path.read_text(encoding="utf-8"))
            self.assertTrue(matrix, "matrix must not be empty")
        finally:
            for stale in OUT_DIR.glob("host-*.json"):
                stale.unlink(missing_ok=True)


if __name__ == "__main__":
    unittest.main()
