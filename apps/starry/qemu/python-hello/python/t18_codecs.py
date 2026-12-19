import codecs
import unittest


class CodecsTests(unittest.TestCase):
    def test_utf8(self):
        self.assertEqual(codecs.encode("中", "utf-8"), b"\xe4\xb8\xad")

    def test_utf16(self):
        self.assertEqual(codecs.decode(codecs.BOM_UTF16_LE + b"A\x00", "utf-16"), "A")

    def test_bom(self):
        self.assertEqual(codecs.decode(codecs.BOM_UTF8 + b"abc", "utf-8-sig"), "abc")

    def test_replace(self):
        self.assertEqual(codecs.encode("a中", "ascii", "replace"), b"a?")

    def test_ignore(self):
        self.assertEqual(codecs.decode(b"x\xffy", "ascii", "ignore"), "xy")

    def test_invalid_ascii(self):
        with self.assertRaises(UnicodeEncodeError):
            codecs.encode("茶", "ascii")

    def test_unknown_encoding(self):
        with self.assertRaises(LookupError):
            codecs.lookup("not-an-encoding")

    def test_chunks(self):
        self.assertEqual(list(codecs.iterdecode([b"a", b"b"], "utf-8")), ["a", "b"])

    def test_utf8_split_across_chunks(self):
        decoder = codecs.getincrementaldecoder("utf-8")()
        self.assertEqual(decoder.decode(b"A\xe4\xb8"), "A")
        self.assertEqual(decoder.decode(b"\xadB", final=True), "中B")
        with self.assertRaises(UnicodeDecodeError):
            decoder.decode(b"\xe4", final=True)


if __name__ == "__main__":
    unittest.main()
