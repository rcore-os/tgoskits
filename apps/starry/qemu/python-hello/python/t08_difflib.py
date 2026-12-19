import difflib
import unittest


class DifflibTests(unittest.TestCase):
    def test_ratio(self):
        self.assertEqual(difflib.SequenceMatcher(None, "abcd", "ab").ratio(), 2 / 3)

    def test_longest(self):
        self.assertEqual(
            difflib.SequenceMatcher(None, "cat", "bat").find_longest_match(),
            (1, 1, 2),
        )

    def test_close_match(self):
        self.assertEqual(difflib.get_close_matches("appel", ["apple", "pear"]), ["apple"])

    def test_restore(self):
        delta = list(difflib.ndiff(["a", "b"], ["a", "c"]))
        self.assertEqual(list(difflib.restore(delta, 1)), ["a", "b"])
        self.assertEqual(list(difflib.restore(delta, 2)), ["a", "c"])

    def test_unified(self):
        lines = list(difflib.unified_diff(["a"], ["b"], lineterm=""))
        self.assertEqual(lines[-2:], ["-a", "+b"])

    def test_unchanged(self):
        self.assertEqual(list(difflib.context_diff(["a"], ["a"])), [])

    def test_invalid_cutoff(self):
        with self.assertRaises(ValueError):
            difflib.get_close_matches("a", ["a"], cutoff=2)

    def test_invalid_side(self):
        with self.assertRaises(ValueError):
            list(difflib.restore([], 3))

    def test_diff_replacement_and_insertion(self):
        changes = difflib.SequenceMatcher(None, "abc", "axcd").get_opcodes()
        self.assertEqual(changes, [
            ("equal", 0, 1, 0, 1),
            ("replace", 1, 2, 1, 2),
            ("equal", 2, 3, 2, 3),
            ("insert", 3, 3, 3, 4),
        ])


if __name__ == "__main__":
    unittest.main()
