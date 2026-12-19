import unittest
from fractions import Fraction


class FractionsTests(unittest.TestCase):
    def test_parse(self):
        self.assertEqual(Fraction("1.25"), Fraction(5, 4))

    def test_negative_denominator(self):
        self.assertEqual(Fraction(3, -6), Fraction(-1, 2))

    def test_addition(self):
        self.assertEqual(Fraction(1, 3) + Fraction(1, 6), Fraction(1, 2))

    def test_multiply(self):
        self.assertEqual(Fraction(3, 7) * Fraction(14, 9), Fraction(2, 3))

    def test_division(self):
        self.assertEqual(Fraction(1, 2) / Fraction(2, 3), Fraction(3, 4))

    def test_comparison(self):
        self.assertLess(Fraction(1, 3), Fraction(2, 5))

    def test_approximation(self):
        self.assertEqual(Fraction("3.14159").limit_denominator(10), Fraction(22, 7))

    def test_invalid_number(self):
        with self.assertRaises(ValueError):
            Fraction("abc")

    def test_fraction_reduction(self):
        ratio = Fraction(6, -8) + Fraction(1, 2)
        self.assertEqual((ratio.numerator, ratio.denominator), (-1, 4))
        with self.assertRaises(ZeroDivisionError):
            Fraction(1, 0)


if __name__ == "__main__":
    unittest.main()
