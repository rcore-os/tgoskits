import binascii
import unittest


class BinasciiTests(unittest.TestCase):
    def test_hex_separator(self):
        self.assertEqual(binascii.hexlify(b"abc", b":"), b"61:62:63")

    def test_checksum(self):
        self.assertEqual(binascii.crc32(b"123456789"), 0xCBF43926)

    def test_incremental_crc(self):
        start = binascii.crc32(b"123")
        self.assertEqual(binascii.crc32(b"456789", start), 0xCBF43926)

    def test_hqx(self):
        self.assertEqual(binascii.crc_hqx(b"123456789", 0), 0x31C3)

    def test_base64(self):
        self.assertEqual(binascii.b2a_base64(b"foo"), b"Zm9v\n")
        self.assertEqual(binascii.a2b_base64(b"Zm9v"), b"foo")

    def test_quoted_printable(self):
        self.assertEqual(binascii.b2a_qp(b"a=b"), b"a=3Db")
        self.assertEqual(binascii.a2b_qp(b"=41"), b"A")

    def test_uuencode(self):
        self.assertEqual(binascii.a2b_uu(binascii.b2a_uu(b"abc")), b"abc")

    def test_invalid_hex(self):
        with self.assertRaises(binascii.Error):
            binascii.unhexlify(b"zz")

    def test_binascii_hex_frame(self):
        self.assertEqual(binascii.unhexlify(b"00Fe42"), b"\x00\xfeB")
        with self.assertRaises(binascii.Error):
            binascii.unhexlify(b"123")


if __name__ == "__main__":
    unittest.main()
