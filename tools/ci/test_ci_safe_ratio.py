import subprocess
import sys
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("check_safe_ratio.py")
HEADER = "scope,group,package,relative_path,file_count,safe_lines,unsafe_lines,total_lines,safe_percent"


def run_gate(*lines):
    data = "\n".join(lines)
    return subprocess.run(
        [sys.executable, str(SCRIPT)],
        input=data + ("\n" if data else ""),
        text=True,
        capture_output=True,
        check=False,
    )


class SafeRatioGateTests(unittest.TestCase):
    def test_uses_raw_overall_counts_at_display_boundary(self):
        for safe_lines, expected in ((84999, 1), (85000, 0), (85001, 0)):
            with self.subTest(safe_lines=safe_lines):
                result = run_gate(
                    HEADER,
                    "group,low,,low,1,1,99999,100000,0.00%",
                    f"overall,,,.,1,{safe_lines},{100000 - safe_lines},100000,85.00%",
                )
                self.assertEqual(result.returncode, expected, result.stderr)

    def test_rejects_invalid_reports(self):
        cases = (
            (),
            ("wrong,header",),
            (HEADER, "group,low,,low,1,1,99999,100000,0.00%"),
            (HEADER, "overall,,,.,1,90000,10000,100000,90.00%",
             "overall,,,.,1,90000,10000,100000,90.00%"),
            (HEADER, "overall,,,.,1,-1,10001,10000,0.00%"),
            (HEADER, "overall,,,.,1,abc,10000,10000,0.00%"),
            (HEADER, "overall,,,.,1,90000,0,100000,90.00%"),
            (HEADER, "overall,,,.,0,0,0,0,N/A"),
        )
        for lines in cases:
            with self.subTest(lines=lines):
                result = run_gate(*lines)
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(result.stderr)
                self.assertNotIn("Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
