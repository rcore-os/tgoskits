import io
import pickle
import unittest


class PickleTests(unittest.TestCase):
    def test_protocols(self):
        for version in range(pickle.HIGHEST_PROTOCOL + 1):
            data = pickle.dumps(("茶", -1), protocol=version)
            self.assertEqual(pickle.loads(data), ("茶", -1))

    def test_binary_header(self):
        self.assertEqual(pickle.dumps(10, protocol=4)[:2], b"\x80\x04")

    def test_nested(self):
        data = {"values": [1, False, None, b"x"]}
        self.assertEqual(pickle.loads(pickle.dumps(data)), data)

    def test_large_integer(self):
        self.assertEqual(pickle.loads(pickle.dumps(2**120)), 2**120)

    def test_cycle(self):
        data = []
        data.append(data)
        restored = pickle.loads(pickle.dumps(data))
        self.assertIs(restored[0], restored)

    def test_stream(self):
        buf = io.BytesIO()
        pickle.dump(1, buf)
        pickle.dump(2, buf)
        buf.seek(0)
        self.assertEqual(pickle.load(buf), 1)
        self.assertEqual(pickle.load(buf), 2)

    def test_empty(self):
        with self.assertRaises(EOFError):
            pickle.loads(b"")

    def test_corrupt(self):
        with self.assertRaises(pickle.UnpicklingError):
            pickle.loads(b"!")

    def test_pickle_preserves_shared_data(self):
        shared = [b"\x00\xff", None]
        restored = pickle.loads(pickle.dumps((shared, shared), protocol=4))
        self.assertEqual(restored, (shared, shared))
        self.assertIs(restored[0], restored[1])
        self.assertIsNot(restored[0], shared)


if __name__ == "__main__":
    unittest.main()
