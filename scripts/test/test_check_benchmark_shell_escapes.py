import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("check_benchmark_shell_escapes.py")

DETACH_STEP = """
[[shell_check_steps]]
shell_prefix = "orangepi@orangepi5plus:~"
shell_cmd = "\\u0018h"
success_regex = ["[Dd]etached VM\\\\[1\\\\] console"]
timeout = 20
"""


class BenchmarkShellEscapeGateTests(unittest.TestCase):
    def run_gate(self, document: str):
        with tempfile.TemporaryDirectory() as temp_dir:
            config = Path(temp_dir) / "board-fixture.toml"
            config.write_text(document, encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(SCRIPT), str(config)],
                text=True,
                capture_output=True,
                check=False,
            )

    def test_accepts_the_single_backslash_detach_escape(self):
        result = self.run_gate(DETACH_STEP)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("detach step", result.stdout)
        self.assertIn("len=2", result.stdout)

    def test_rejects_a_doubled_backslash_detach_escape(self):
        result = self.run_gate(DETACH_STEP.replace('"\\u0018h"', '"\\\\u0018h"'))
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not the detach sequence", result.stderr)
        self.assertIn("literal text", result.stderr)

    def test_rejects_the_detach_sequence_on_a_step_that_does_not_detach(self):
        document = (
            '[[shell_check_steps]]\nshell_cmd = "\\u0018h"\nsuccess_regex = ["^ok$"]\n'
        )
        result = self.run_gate(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("does not wait for a detached console", result.stderr)

    def test_rejects_an_escaped_newline_outside_shell_quoting(self):
        document = (
            '[[shell_check_steps]]\n'
            'shell_cmd = "echo ready\\\\n"\n'
            'success_regex = ["^ready$"]\n'
        )
        result = self.run_gate(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("literal text", result.stderr)

    def test_allows_an_escaped_newline_inside_shell_quoting(self):
        document = (
            "[[shell_check_steps]]\n"
            "shell_cmd = \"printf '\\\\nready\\\\n'\\n\"\n"
            'success_regex = ["^ready$"]\n'
        )
        result = self.run_gate(document)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
