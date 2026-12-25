import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("check_shell_escapes.py")

DETACH_STEP = """
[[shell_check_steps]]
shell_prefix = "orangepi@orangepi5plus:~"
shell_cmd = "\\u0018h"
success_regex = ["[Dd]etached VM\\\\[1\\\\] console"]
timeout = 20
"""

TERMINAL_CONTROL_DOCUMENT = (
    "[[shell_check_steps]]\n"
    'shell_cmd = "discard\\u0015word\\u0017\\u0001\\u0001echo \\u0005tail'
    '\\u001b[D\\u000b"\n'
    'success_regex = ["^terminal-edited$"]\n'
    "[[shell_check_steps]]\n"
    'shell_cmd = "bad-command\\u0003echo \\u001b[FOK"\n'
    'success_regex = ["^terminal-canceled$"]\n'
)


class ShellEscapeGateTests(unittest.TestCase):
    def run_gate(self, document: str):
        with tempfile.TemporaryDirectory() as temp_dir:
            config = Path(temp_dir) / "board-fixture.toml"
            config.write_text(document, encoding="utf-8")
            return self.run_script(SCRIPT, [str(config)])

    def run_script(self, script: Path, arguments=()):
        return subprocess.run(
            [sys.executable, str(script), *arguments],
            text=True,
            capture_output=True,
            check=False,
        )

    def copy_script(self, root: Path) -> Path:
        script = root / "scripts" / "test" / SCRIPT.name
        script.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(SCRIPT, script)
        return script

    def write_config(self, root: Path, relative: str, document: str) -> Path:
        config = root / relative
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(document, encoding="utf-8")
        return config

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

    def test_accepts_axvisor_console_return_and_switch_commands(self):
        document = (
            "[[shell_check_steps]]\n"
            'shell_cmd = "\\u0018h"\n'
            'success_regex = ["axvisor:/$"]\n'
            "[[shell_check_steps]]\n"
            'shell_cmd = "\\u0018hvm console 1"\n'
            "[[shell_check_steps]]\n"
            'shell_cmd = "\\u0018h"\n'
            "timeout = 1\n"
        )
        result = self.run_gate(document)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_a_detach_byte_outside_the_leading_detach_sequence(self):
        document = (
            "[[shell_check_steps]]\n"
            'shell_cmd = "echo before\\u0018h"\n'
            'success_regex = ["^done$"]\n'
        )
        result = self.run_gate(document)
        self.assertEqual(result.returncode, 1)
        self.assertIn("outside a leading", result.stderr)

    def test_default_scan_covers_benchmark_axvisor_and_suite_roots(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir).resolve()
            script = self.copy_script(root)
            self.write_config(root, "benchmarks/case.toml", DETACH_STEP)
            self.write_config(root, "test-suit/axvisor/case.toml", DETACH_STEP)
            invalid = DETACH_STEP.replace('"\\u0018h"', '"\\\\u0018h"')
            self.write_config(root, "apps/suite/case.toml", invalid)

            result = self.run_script(script)

            self.assertEqual(result.returncode, 1)
            self.assertIn("detach step benchmarks/case.toml", result.stdout)
            self.assertIn("detach step test-suit/axvisor/case.toml", result.stdout)
            self.assertIn("apps/suite/case.toml", result.stderr)
            self.assertIn("in 3 shell-check config(s)", result.stderr)

    def test_default_entry_accepts_repository_configs(self):
        result = self.run_script(SCRIPT)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("ok: no shell escape violation in ", result.stdout)

    def test_terminal_controls_are_allowed_only_in_axvisor_test_roots(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir).resolve()
            script = self.copy_script(root)
            benchmark = self.write_config(
                root, "benchmarks/case.toml", TERMINAL_CONTROL_DOCUMENT
            )
            test_suit = self.write_config(
                root, "test-suit/axvisor/case.toml", TERMINAL_CONTROL_DOCUMENT
            )
            suite = self.write_config(
                root, "apps/suite/case.toml", TERMINAL_CONTROL_DOCUMENT
            )

            benchmark_result = self.run_script(script, [str(benchmark)])
            self.assertEqual(benchmark_result.returncode, 1)
            self.assertIn("control bytes", benchmark_result.stderr)

            for config in (test_suit, suite):
                with self.subTest(config=config.relative_to(root)):
                    result = self.run_script(script, [str(config)])
                    self.assertEqual(result.returncode, 0, result.stderr)

    def test_axvisor_test_roots_still_reject_misplaced_detach_byte(self):
        document = (
            "[[shell_check_steps]]\n"
            'shell_cmd = "echo before\\u0018h"\n'
            'success_regex = ["^done$"]\n'
        )
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir).resolve()
            script = self.copy_script(root)

            for relative in (
                "test-suit/axvisor/case.toml",
                "apps/suite/case.toml",
            ):
                config = self.write_config(root, relative, document)
                with self.subTest(config=relative):
                    result = self.run_script(script, [str(config)])
                    self.assertEqual(result.returncode, 1)
                    self.assertIn("outside a leading", result.stderr)

    def test_explicit_path_keeps_the_existing_single_file_behavior(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir).resolve()
            script = self.copy_script(root)
            invalid = DETACH_STEP.replace('"\\u0018h"', '"\\\\u0018h"')
            self.write_config(root, "apps/suite/case.toml", invalid)
            explicit = self.write_config(root, "explicit/valid.toml", DETACH_STEP)

            result = self.run_script(script, [str(explicit)])

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("in 1 shell-check config(s)", result.stdout)


if __name__ == "__main__":
    unittest.main()
