import html
import unittest


class HtmlTests(unittest.TestCase):
    def test_apostrophe(self):
        self.assertEqual(html.escape("'"), "&#x27;")

    def test_keep_quotes(self):
        self.assertEqual(html.escape('"<&>"', quote=False), '"&lt;&amp;&gt;"')

    def test_double_escape(self):
        self.assertEqual(html.escape("&amp;"), "&amp;amp;")

    def test_decimal_entity(self):
        self.assertEqual(html.unescape("&#65;"), "A")

    def test_named_entities(self):
        self.assertEqual(html.unescape("&copy;&nbsp;"), "©\xa0")

    def test_unknown(self):
        self.assertEqual(html.unescape("&noSuchEntity;"), "&noSuchEntity;")

    def test_invalid_codepoint(self):
        self.assertEqual(html.unescape("&#x110000;"), "\ufffd")

    def test_unicode(self):
        self.assertEqual(html.unescape("茶&#x1F600;"), "茶😀")

    def test_html_entities(self):
        escaped = html.escape('<a title="A&B">')
        self.assertEqual(escaped, "&lt;a title=&quot;A&amp;B&quot;&gt;")
        self.assertEqual(html.unescape("&#x4E2D;&amp;lt;"), "中&lt;")


if __name__ == "__main__":
    unittest.main()
