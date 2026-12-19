import unittest
import urllib.parse


class UrllibParseTests(unittest.TestCase):
    def test_components(self):
        url = urllib.parse.urlparse("https://EXAMPLE.org:443/test")
        self.assertEqual((url.hostname, url.port), ("example.org", 443))

    def test_join(self):
        self.assertEqual(
            urllib.parse.urljoin("https://example.org/a/b", "../c"),
            "https://example.org/c",
        )

    def test_rebuild(self):
        parts = ("https", "example.org", "/p", "a=1", "x")
        self.assertEqual(urllib.parse.urlunsplit(parts), "https://example.org/p?a=1#x")

    def test_quote(self):
        self.assertEqual(urllib.parse.quote("a/b c", safe=""), "a%2Fb%20c")

    def test_decode(self):
        self.assertEqual(urllib.parse.unquote_plus("%E4%B8%AD+a%2Bb"), "中 a+b")

    def test_multi_value(self):
        self.assertEqual(urllib.parse.urlencode({"k": [1, 2]}, doseq=True), "k=1&k=2")

    def test_fragment(self):
        self.assertEqual(urllib.parse.urldefrag("a#b"), ("a", "b"))

    def test_invalid_port(self):
        url = urllib.parse.urlsplit("https://example.org:65536")
        with self.assertRaises(ValueError):
            getattr(url, "port")

    def test_strict_query(self):
        with self.assertRaises(ValueError):
            urllib.parse.parse_qs("bad", strict_parsing=True)

    def test_url_query_duplicates_and_escaping(self):
        url = urllib.parse.urlsplit("https://example.invalid/a?x=a+b&x=%2B&empty=#part")
        self.assertEqual((url.path, url.fragment), ("/a", "part"))
        self.assertEqual(urllib.parse.parse_qsl(url.query, keep_blank_values=True),
                         [("x", "a b"), ("x", "+"), ("empty", "")])

        self.assertEqual(urllib.parse.urlencode({"q": "中 +"}), "q=%E4%B8%AD+%2B")


if __name__ == "__main__":
    unittest.main()
