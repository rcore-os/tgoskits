import textwrap
import unittest


class TextwrapTests(unittest.TestCase):
    def test_fill(self):
        self.assertEqual(textwrap.fill("ab cd ef", width=5), "ab cd\nef")

    def test_indent(self):
        self.assertEqual(textwrap.indent("a\n\nb", "> "), "> a\n\n> b")

    def test_dedent(self):
        self.assertEqual(textwrap.dedent("  a\n    b"), "a\n  b")

    def test_shorten(self):
        self.assertEqual(
            textwrap.shorten("one two three", width=7, placeholder="..."),
            "one...",
        )

    def test_split_long_word(self):
        self.assertEqual(textwrap.wrap("abcdef", width=3), ["abc", "def"])

    def test_limit_lines(self):
        self.assertEqual(
            textwrap.wrap("a b c d e", width=5, max_lines=1, placeholder=".."),
            ["a b.."],
        )

    def test_hanging_indent(self):
        wrapper = textwrap.TextWrapper(width=4, subsequent_indent="> ")
        self.assertEqual(wrapper.wrap("a bb c"), ["a bb", "> c"])

    def test_invalid_width(self):
        with self.assertRaises(ValueError):
            textwrap.wrap("test", width=0)

    def test_wrap_word_boundaries(self):
        lines = textwrap.wrap("a bb   ccccc d", width=4, break_long_words=False)
        self.assertEqual(lines, ["a bb", "ccccc", "d"])
        self.assertEqual(textwrap.wrap("   "), [])


if __name__ == "__main__":
    unittest.main()
