import shlex
import unittest


class ShlexTests(unittest.TestCase):
    def test_comments(self):
        self.assertEqual(shlex.split("a # note", comments=True), ["a"])

    def test_literal_hash(self):
        self.assertEqual(shlex.split("a #b"), ["a", "#b"])

    def test_safe_word(self):
        self.assertEqual(shlex.quote("a-b_1"), "a-b_1")

    def test_quoted_space(self):
        self.assertEqual(shlex.quote("a b"), "'a b'")

    def test_join(self):
        args = ["a b", "it's", ""]
        self.assertEqual(shlex.split(shlex.join(args)), args)

    def test_empty(self):
        self.assertEqual(shlex.split("   "), [])

    def test_punctuation(self):
        tokens = shlex.shlex("a&&b", posix=True, punctuation_chars=True)
        self.assertEqual(list(tokens), ["a", "&&", "b"])

    def test_escaped_quote(self):
        self.assertEqual(shlex.split(r'"a\"b"'), ['a"b'])

    def test_shlex_quoted_and_empty_arguments(self):
        self.assertEqual(shlex.split(r'''task "two words" '' a\ b'''),
                         ["task", "two words", "", "a b"])

        with self.assertRaises(ValueError):
            shlex.split("task 'unfinished")


if __name__ == "__main__":
    unittest.main()
