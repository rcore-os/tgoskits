import re
import unittest


class ReTests(unittest.TestCase):
    def test_match(self):
        self.assertIsNone(re.match("ab", "cab"))
        self.assertEqual(re.search("ab", "cab").span(), (1, 3))

    def test_findall(self):
        self.assertEqual(re.findall(r"\d+", "x=10 y=2"), ["10", "2"])

    def test_split(self):
        self.assertEqual(re.split(r"[, ]+", "a, b c"), ["a", "b", "c"])

    def test_replace(self):
        self.assertEqual(re.subn(r"\d+", "#", "a1b22"), ("a#b#", 2))

    def test_backreference(self):
        self.assertEqual(re.findall(r"\b(\w+) \1\b", "go go stop"), ["go"])

    def test_flags(self):
        self.assertEqual(re.findall("^hi", "Hi\nHI", re.I | re.M), ["Hi", "HI"])

    def test_escaping(self):
        self.assertIsNotNone(re.fullmatch(re.escape("a+b"), "a+b"))

    def test_invalid_pattern(self):
        with self.assertRaises(re.error):
            re.compile("(")

    def test_lookahead(self):
        self.assertEqual(re.findall(r"\d+(?=ms)", "12ms 5s"), ["12"])

    def test_positions(self):
        self.assertEqual([m.start() for m in re.finditer("a", "aba")], [0, 2])

    def test_regex_named_fields(self):
        assignment = re.compile(r"(?P<key>\w+)=(?P<value>-?\d+)")
        self.assertEqual(assignment.sub(r"\g<value>:\g<key>", "温度=-3 mode=2"),
                         "-3:温度 2:mode")

        self.assertIsNone(assignment.fullmatch("mode=2x"))


if __name__ == "__main__":
    unittest.main()
