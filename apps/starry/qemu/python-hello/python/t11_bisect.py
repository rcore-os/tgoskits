import bisect
import unittest


class BisectTests(unittest.TestCase):
    def test_before_first(self):
        self.assertEqual(bisect.bisect_left([2, 4], 1), 0)

    def test_after_last(self):
        self.assertEqual(bisect.bisect([2, 4], 6), 2)

    def test_subrange(self):
        self.assertEqual(bisect.bisect_left([0, 1, 2, 3], 1, 2, 4), 2)

    def test_upper_limit(self):
        self.assertEqual(bisect.bisect_right([1, 2, 3], 3, 0, 2), 2)

    def test_custom_key(self):
        self.assertEqual(bisect.bisect_left(["a", "bbb"], 2, key=len), 1)

    def test_insert_left(self):
        words = ["a", "cc"]
        bisect.insort_left(words, "bb", key=len)
        self.assertEqual(words, ["a", "bb", "cc"])

    def test_insert_right(self):
        words = ["a", "cc"]
        bisect.insort_right(words, "bb", key=len)
        self.assertEqual(words, ["a", "cc", "bb"])

    def test_negative_start(self):
        with self.assertRaises(ValueError):
            bisect.bisect_left([1], 0, lo=-1)

    def test_bisect_duplicate_range(self):
        keys = [1, 4, 4, 7]
        bounds = bisect.bisect_left(keys, 4), bisect.bisect_right(keys, 4)
        self.assertEqual(bounds, (1, 3))
        self.assertEqual(bisect.bisect_left([], 4), 0)


if __name__ == "__main__":
    unittest.main()
