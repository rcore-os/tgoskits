import unittest
from array import array


class ArrayTests(unittest.TestCase):
    def test_append(self):
        items = array("i", [1])
        items.extend([2, 3])
        self.assertEqual(items.tolist(), [1, 2, 3])

    def test_remove(self):
        items = array("i", [3, 1, 3])
        items.remove(3)
        self.assertEqual(items.tolist(), [1, 3])

    def test_signed(self):
        data = array("b", [-1, 0, 1])
        self.assertEqual(data.tobytes(), b"\xff\x00\x01")

    def test_from_bytes(self):
        data = array("B")
        data.frombytes(b"AB")
        self.assertEqual(data.tolist(), [65, 66])

    def test_swap(self):
        data = array("H", [0x1234])
        data.byteswap()
        self.assertEqual(data[0], 0x3412)

    def test_unaligned(self):
        with self.assertRaises(ValueError):
            array("i").frombytes(b"x")

    def test_bounds(self):
        with self.assertRaises(IndexError):
            array("i", [5]).pop(1)

    def test_invalid_item(self):
        with self.assertRaises(TypeError):
            array("i").append("x")

    def test_array_unsigned_bytes(self):
        data = array("B", [0, 127, 255])
        data[1:2] = array("B", [128, 1])
        self.assertEqual(data.tobytes(), b"\x00\x80\x01\xff")
        with self.assertRaises(OverflowError):
            data.append(256)


if __name__ == "__main__":
    unittest.main()
