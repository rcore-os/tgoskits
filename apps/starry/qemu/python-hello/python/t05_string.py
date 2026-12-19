import string
import unittest


class StringTests(unittest.TestCase):
    def test_capwords(self):
        self.assertEqual(string.capwords("  aBc  deF "), "Abc Def")

    def test_capwords_separator(self):
        self.assertEqual(string.capwords("x-y", "-"), "X-Y")

    def test_safe_template(self):
        self.assertEqual(string.Template("$x/$y").safe_substitute(x=3), "3/$y")

    def test_invalid_template(self):
        with self.assertRaises(ValueError):
            string.Template("$!").substitute()

    def test_identifiers(self):
        self.assertEqual(string.Template("$x/$y/$x").get_identifiers(), ["x", "y"])

    def test_format_number(self):
        self.assertEqual(string.Formatter().format("{:04x}", 255), "00ff")

    def test_format_index(self):
        self.assertEqual(string.Formatter().format("{0[1]}", ["a", "b"]), "b")

    def test_missing_field(self):
        with self.assertRaises(KeyError):
            string.Formatter().format("{name}")

    def test_template_escaping_and_missing_key(self):
        template = string.Template("$$${amount} for $item")
        self.assertEqual(template.substitute(amount=5, item="茶"), "$5 for 茶")
        with self.assertRaises(KeyError):
            template.substitute(amount=5)


if __name__ == "__main__":
    unittest.main()
