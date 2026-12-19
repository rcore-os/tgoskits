import math
import unittest


class MathTests(unittest.TestCase):
    def test_sqrt(self):
        self.assertEqual(math.sqrt(16), 4.0)

    def test_negative_sqrt(self):
        with self.assertRaises(ValueError):
            math.sqrt(-1)

    def test_factorial(self):
        self.assertEqual(math.factorial(5), 120)
        self.assertEqual(math.factorial(0), 1)

    def test_gcd_lcm(self):
        self.assertEqual(math.gcd(-12, 18), 6)
        self.assertEqual(math.lcm(12, 18), 36)

    def test_selection(self):
        self.assertEqual(math.comb(5, 2), 10)
        self.assertEqual(math.perm(5, 2), 20)

    def test_powers(self):
        self.assertEqual(math.pow(2, -3), 0.125)
        self.assertEqual(math.log2(1024), 10)

    def test_log_domain(self):
        with self.assertRaises(ValueError):
            math.log(0)

    def test_angles(self):
        self.assertAlmostEqual(math.sin(math.radians(30)), 0.5)
        self.assertAlmostEqual(math.cos(math.pi), -1)

    def test_rounding(self):
        self.assertEqual(math.floor(-1.2), -2)
        self.assertEqual(math.ceil(-1.2), -1)
        self.assertEqual(math.trunc(-1.2), -1)

    def test_distance(self):
        self.assertEqual(math.hypot(3, 4), 5)
        self.assertEqual(math.dist((1, 2), (4, 6)), 5)

    def test_stable_sum(self):
        self.assertEqual(math.fsum([1e16, 1, -1e16]), 1)

    def test_special_values(self):
        self.assertTrue(math.isnan(math.nan))
        self.assertTrue(math.isinf(-math.inf))
        self.assertFalse(math.isfinite(math.nan))

    def test_tolerance(self):
        self.assertTrue(math.isclose(0.1 + 0.2, 0.3))
        self.assertFalse(math.isclose(1, 1.1))

    def test_math_integer_boundary(self):
        root = (1 << 64) + 1
        self.assertEqual(math.isqrt(root * root - 1), root - 1)
        self.assertEqual(math.isqrt(root * root), root)
        with self.assertRaises(ValueError):
            math.isqrt(-1)


if __name__ == "__main__":
    unittest.main()
