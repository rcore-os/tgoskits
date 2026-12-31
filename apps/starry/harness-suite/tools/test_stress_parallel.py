"""Smoke for tools/stress-parallel.sh (stress harness, outer parallelism).

`run-all.sh` owns a single output directory and clears it per round, so
parallel rounds must not share it; the stress orchestrator therefore drives
`harness-suite run` directly, one worker per concurrent agent session, each
with its own workdir and json-out. This test pins the orchestration shape
from a --dry-run without launching agents.
"""

import pathlib
import shutil
import subprocess
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "tools" / "stress-parallel.sh"


class StressParallelDryRunTest(unittest.TestCase):
    def test_dry_run_emits_one_worker_per_round_with_unique_paths(self):
        self.assertTrue(SCRIPT.is_file(), "tools/stress-parallel.sh must exist")
        result = subprocess.run(
            ["bash", str(SCRIPT), "--dry-run", "-n", "3", "fake"],
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = [
            line
            for line in result.stdout.splitlines()
            if line.startswith("worker ")
        ]
        self.assertEqual(len(lines), 3, result.stdout)
        json_outs = set()
        workdirs = set()
        for line in lines:
            self.assertIn("--agent fake", line, line)
            self.assertIn("--registry ", line, line)
            self.assertIn("--workdir ", line, line)
            self.assertIn("--json-out ", line, line)
            json_outs.add(line.split("--json-out ", 1)[1].strip())
            workdirs.add(line.split("--workdir ", 1)[1].split(" --json-out", 1)[0])
        self.assertEqual(len(json_outs), 3, "each worker needs its own json-out")
        self.assertEqual(len(workdirs), 3, "each worker needs its own workdir")

    def test_rejects_non_positive_rounds(self):
        result = subprocess.run(
            ["bash", str(SCRIPT), "--dry-run", "-n", "0", "fake"],
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("-n", result.stderr, result.stderr)


if __name__ == "__main__":
    unittest.main()
