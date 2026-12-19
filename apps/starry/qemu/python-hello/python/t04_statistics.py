import statistics
import unittest


class StatisticsTests(unittest.TestCase):
    def test_even_medians(self):
        self.assertEqual(statistics.median_low([4, 1, 3, 2]), 2)
        self.assertEqual(statistics.median_high([4, 1, 3, 2]), 3)

    def test_modes(self):
        self.assertEqual(statistics.mode("aacb"), "a")
        self.assertEqual(statistics.multimode("baab"), ["b", "a"])

    def test_variance(self):
        self.assertEqual(statistics.variance([1, 2, 3]), 1)
        self.assertEqual(statistics.pvariance([0, 2]), 1)

    def test_stdev(self):
        self.assertEqual(statistics.stdev([2, 4, 6]), 2)

    def test_quantiles(self):
        self.assertEqual(statistics.quantiles(range(1, 8)), [2, 4, 6])

    def test_weighted_mean(self):
        self.assertEqual(statistics.fmean([1, 5], weights=[3, 1]), 2)

    def test_correlation(self):
        self.assertAlmostEqual(statistics.correlation([1, 2, 3], [6, 4, 2]), -1)

    def test_regression(self):
        self.assertEqual(statistics.linear_regression([1, 2, 3], [3, 5, 7]), (2, 1))

    def test_short_sample(self):
        with self.assertRaises(statistics.StatisticsError):
            statistics.variance([1])

    def test_statistics_unsorted_samples(self):
        samples = [12, 2, 8, 4]
        self.assertEqual(statistics.median(samples), 6)
        self.assertEqual(statistics.mean(samples), 6.5)
        with self.assertRaises(statistics.StatisticsError):
            statistics.mean([])


if __name__ == "__main__":
    unittest.main()
