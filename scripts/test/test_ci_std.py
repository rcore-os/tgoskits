#!/usr/bin/env python3

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RUNNER = Path(__file__).resolve().with_name("ci_std.sh")


class StdCiRunnerTests(unittest.TestCase):
    def test_delegation_auxiliary_checks_and_failures_preserve_the_command_boundary(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binaries = root / "bin"
            binaries.mkdir()
            cargo = binaries / "cargo"
            cargo.write_text(
                f"#!{sys.executable}\n"
                "import json,os,sys\n"
                "with open(os.environ['STD_CI_EVENTS'],'a') as out:\n"
                " out.write(json.dumps(sys.argv[1:])+'\\n')\n"
                "phase='std' if sys.argv[1:3]==['xtask','test'] else 'auxiliary'\n"
                "sys.exit(int(os.environ['STD_CI_FAILURE_CODE']) if "
                "phase==os.environ['STD_CI_FAILURE_PHASE'] else 0)\n"
            )
            cargo.chmod(0o755)
            sfdisk = binaries / "sfdisk"
            sfdisk.write_text("#!/bin/sh\nexit 0\n")
            sfdisk.chmod(0o755)
            download = root / "apps/starry/linux-perf/test-download.sh"
            download.parent.mkdir(parents=True)
            download.write_text("printf '[\"download\"]\\n' >>\"$STD_CI_EVENTS\"\n")
            prebuild = root / "tools/qperf/tests/prebuild.py"
            prebuild.parent.mkdir(parents=True)
            prebuild.write_text(
                "import os\n"
                "with open(os.environ['STD_CI_EVENTS'],'a') as out:\n"
                " out.write('[\"prebuild\"]\\n')\n"
            )
            arguments = ["--since", "a ref with spaces", "--shard", "1/4"]
            std = ["xtask", "test", *arguments]
            cross = ["xtask", "cross-test", "--arch", "aarch64", "-p", "task-switch", "--no-default-features"]
            qperf = ["test", "-p", "qperf", "--test", "reg"]
            complete = [std, ["download"], cross, qperf, ["prebuild"]]
            for auxiliary, phase, code, expected in [
                (False, "none", 0, [std]),
                (True, "none", 0, complete),
                (True, "std", 17, [std]),
                (True, "auxiliary", 23, complete[:3]),
            ]:
                with self.subTest(auxiliary=auxiliary, failure_phase=phase):
                    events = root / "events.jsonl"
                    events.write_text("")
                    environment = os.environ | {
                        "PATH": str(binaries) + os.pathsep + os.environ["PATH"],
                        "TGOSKITS_PREBUILT_CONTAINER": "1",
                        "STD_CI_EVENTS": str(events),
                        "STD_CI_FAILURE_PHASE": phase,
                        "STD_CI_FAILURE_CODE": str(code),
                    }
                    command = ["bash", str(RUNNER), *arguments]
                    if auxiliary:
                        command.append("--with-auxiliary-checks")
                    result = subprocess.run(command, cwd=root, env=environment, capture_output=True, text=True)
                    self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                    self.assertEqual([json.loads(line) for line in events.read_text().splitlines()], expected)


if __name__ == "__main__":
    unittest.main()
