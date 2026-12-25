"""Check the offline verdict using the shape of archived Jenkins results."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from board_result import verify_sg2002


class BoardResultTest(unittest.TestCase):
    def test_legacy_report_requires_matching_event_and_clean_counts(self):
        event = {"name": "boot/licheerv-nano-sg2002", "status": "passed", "total": 1}
        junit = {"totalCount": None, "failCount": 0, "skipCount": 0}
        result = {"result": "SUCCESS", "junit": junit, "events": [event], "number": 5}
        self.assertIn("#5", verify_sg2002(result))
        for change in (
            {"result": "FAILURE"}, {"junit": None}, {"events": []},
            {"events": [event, event]}, {"events": [dict(event, name="boot/visionfive2")]},
            {"events": [dict(event, status="failed")]},
            {"junit": dict(junit, totalCount=0)}, {"junit": dict(junit, passCount=2)},
            {"junit": dict(junit, failCount=1)}, {"junit": dict(junit, skipCount=1)},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_sg2002(result | change)


if __name__ == "__main__":
    unittest.main()
