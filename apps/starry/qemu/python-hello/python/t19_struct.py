import struct
import unittest


class StructTests(unittest.TestCase):
    def test_sizes(self):
        self.assertEqual(struct.calcsize("!BI"), 5)
        self.assertEqual(struct.calcsize("<2h"), 4)

    def test_signed(self):
        self.assertEqual(struct.pack("bB", -1, 255), b"\xff\xff")

    def test_float(self):
        self.assertEqual(struct.pack(">f", 1.5), b"\x3f\xc0\x00\x00")

    def test_padding(self):
        self.assertEqual(struct.pack("4s", b"ab"), b"ab\x00\x00")

    def test_offset(self):
        buf = bytearray(4)
        struct.pack_into(">H", buf, 1, 258)
        self.assertEqual(buf, b"\x00\x01\x02\x00")
        self.assertEqual(struct.unpack_from(">H", buf, 1), (258,))

    def test_records(self):
        self.assertEqual(list(struct.iter_unpack("<H", b"\x01\x00\x02\x00")), [(1,), (2,)])

    def test_overflow(self):
        with self.assertRaises(struct.error):
            struct.pack("B", 256)

    def test_partial_record(self):
        with self.assertRaises(struct.error):
            list(struct.iter_unpack("!I", b"abc"))

    def test_struct_network_order_and_short_frame(self):
        frame = b"\x12\x34\xff\xfe"
        self.assertEqual(struct.pack("!Hh", 0x1234, -2), frame)
        self.assertEqual(struct.unpack("<Hh", frame), (0x3412, -257))
        with self.assertRaises(struct.error):
            struct.unpack("!Hh", frame[:-1])


if __name__ == "__main__":
    unittest.main()
