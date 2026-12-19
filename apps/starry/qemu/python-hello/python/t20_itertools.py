import itertools
import unittest


class ItertoolsTests(unittest.TestCase):
    def test_chain(self):
        self.assertEqual(list(itertools.chain([1], [], [2, 3])), [1, 2, 3])

    def test_count(self):
        self.assertEqual(list(itertools.islice(itertools.count(2, 3), 3)), [2, 5, 8])

    def test_cycle(self):
        self.assertEqual(list(itertools.islice(itertools.cycle("ab"), 5)), list("ababa"))

    def test_repeat(self):
        self.assertEqual(list(itertools.repeat(3, 2)), [3, 3])

    def test_product(self):
        self.assertEqual(list(itertools.product([1, 2], "x")), [(1, "x"), (2, "x")])

    def test_permutations(self):
        self.assertEqual(list(itertools.permutations("ab")), [("a", "b"), ("b", "a")])

    def test_combinations(self):
        self.assertEqual(
            list(itertools.combinations("abc", 2)),
            [("a", "b"), ("a", "c"), ("b", "c")],
        )

    def test_accumulate(self):
        self.assertEqual(list(itertools.accumulate([1, 3, 5], initial=0)), [0, 1, 4, 9])

    def test_tee(self):
        a, b = itertools.tee(range(3))
        self.assertEqual(next(a), 0)
        self.assertEqual(list(b), [0, 1, 2])
        self.assertEqual(list(a), [1, 2])

    def test_adjacent(self):
        self.assertEqual(list(itertools.pairwise("abc")), [("a", "b"), ("b", "c")])

    def test_invalid_step(self):
        with self.assertRaises(ValueError):
            itertools.islice([1], 0, 1, 0)

    def test_groupby_consecutive_runs(self):
        groups = itertools.groupby("aabba")
        self.assertEqual([(k, len(list(g))) for k, g in groups],
                         [("a", 2), ("b", 2), ("a", 1)])

    def test_zip_longest_keeps_tail(self):
        rows = itertools.zip_longest([1, 2], ["x"], fillvalue="-")
        self.assertEqual(list(rows), [(1, "x"), (2, "-")])


if __name__ == "__main__":
    unittest.main()
