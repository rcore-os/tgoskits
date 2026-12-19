import base64
import binascii
import unittest


class Base64Tests(unittest.TestCase):
    def test_hex(self):
        self.assertEqual(base64.b16encode(b"\xab"), b"AB")
        self.assertEqual(base64.b16decode(b"ab", casefold=True), b"\xab")

    def test_base32(self):
        self.assertEqual(base64.b32encode(b"foo"), b"MZXW6===")
        self.assertEqual(base64.b32decode(b"MZXW6==="), b"foo")

    def test_base64_padding(self):
        self.assertEqual(base64.b64encode(b"f"), b"Zg==")
        self.assertEqual(base64.b64encode(b"fo"), b"Zm8=")

    def test_urlsafe(self):
        self.assertEqual(base64.urlsafe_b64decode(b"-_8="), b"\xfb\xff")

    def test_ascii85(self):
        self.assertEqual(base64.a85encode(bytes(4)), b"z")
        self.assertEqual(base64.a85decode(b"z"), bytes(4))

    def test_base85(self):
        self.assertEqual(base64.b85encode(bytes(4)), b"00000")
        self.assertEqual(base64.b85decode(b"00000"), bytes(4))

    def test_empty(self):
        self.assertEqual(base64.b64decode(b""), b"")

    def test_invalid_padding(self):
        with self.assertRaises(binascii.Error):
            base64.b64decode(b"Zg")

    def test_base64_strict_alphabet(self):
        self.assertEqual(base64.urlsafe_b64encode(b"\xfb\xff"), b"-_8=")
        self.assertEqual(base64.b64decode(b"+/8=", validate=True), b"\xfb\xff")
        with self.assertRaises(binascii.Error):
            base64.b64decode(b"+!/8=", validate=True)


if __name__ == "__main__":
    unittest.main()
